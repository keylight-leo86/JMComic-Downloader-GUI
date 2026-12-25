//! 版本检查与后台安全自更新：
//! - 优先通过 `github.com/.../releases/latest` 的 `302 Location` 零配额探测最新版本号，避免消耗 `api.github.com` 每小时 60 次匿名配额；
//! - API 限流（403/429）时自动根据固定发布资产命名规则回退直连下载并校验 `SHA256SUMS.txt`；
//! - 智能代理回退：当设置为“跟随系统”但 Windows 全局系统代理未勾选（`ProxyEnable = 0`）导致直连 GitHub 超时时，
//!   自动回退尝试注册表中已登记的本机代理端口（如仅开着浏览器分流的 Clash / v2rayN 端口），彻底解决国内直连超时痛点；
//! - 流式下载采用「单块 20 秒无数据空闲超时」替代固定 180 秒总时长限制，并支持 `StopFlag` 随时一键取消更新；
//! - 强制校验 SHA-256，Windows 下采用 `.old` 原子重命名替换并无黑框重启。

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use flate2::read::DeflateDecoder;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, LOCATION, USER_AGENT};
use reqwest::{Client, NoProxy, StatusCode};
use serde::Deserialize;

use crate::config;
use crate::events::StopFlag;
use crate::http::{detect_configured_windows_proxy, resolve_proxy, ProxySetting};

pub const GITHUB_OWNER: &str = "keylight-leo86";
pub const GITHUB_REPO: &str = "JMComic-Downloader-GUI";
pub const RELEASES_PAGE_URL: &str =
    "https://github.com/keylight-leo86/JMComic-Downloader-GUI/releases";
pub const LATEST_RELEASE_WEB_URL: &str =
    "https://github.com/keylight-leo86/JMComic-Downloader-GUI/releases/latest";
pub const LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/keylight-leo86/JMComic-Downloader-GUI/releases/latest";

const EXE_ASSET_NAME: &str = "JMComic-Downloader-GUI.exe";
const CHECKSUMS_ASSET_NAME: &str = "SHA256SUMS.txt";
/// 解压单文件上限（64 MB），防范损坏或异常膨胀归档。
const MAX_EXTRACTED_EXE_BYTES: u64 = 64 * 1024 * 1024;
/// 流式下载单次读取空闲超时（有数据持续传输则永不超时，断流超过 20 秒快速报错）。
const CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(20);
/// 直连 GitHub 的快速探测超时（避免未勾选系统代理时干等 12 秒）。
const DIRECT_PROBE_TIMEOUT: Duration = Duration::from_millis(2200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateAssetKind {
    Executable,
    ZipArchive,
}

#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub html_url: String,
    pub published_date: Option<String>,
    pub body: String,
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub asset_kind: Option<UpdateAssetKind>,
    pub asset_size: u64,
    pub asset_digest_sha256: Option<String>,
    pub checksums_url: Option<String>,
    /// 检查阶段验证连通成功的实际代理地址（下载更新包时直接复用该通道，无需二次探测等待）。
    pub effective_proxy: Option<String>,
}

#[derive(Debug, Clone)]
pub enum CheckOutcome {
    UpToDate { current: String },
    Available(Box<ReleaseInfo>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateErrorKind {
    Timeout,
    RateLimited,
    Network,
    Verification,
    Permission,
    Cancelled,
    Other,
}

#[derive(Debug, Clone)]
pub struct UpdateError {
    pub kind: UpdateErrorKind,
    pub message: String,
    pub release_url: String,
}

impl UpdateError {
    fn new(
        kind: UpdateErrorKind,
        message: impl Into<String>,
        release_url: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            message: message.into(),
            release_url: release_url.into(),
        }
    }

    pub fn cancelled() -> Self {
        Self::new(
            UpdateErrorKind::Cancelled,
            "已取消本次后台更新下载。",
            RELEASES_PAGE_URL,
        )
    }

    pub fn is_cancelled(&self) -> bool {
        self.kind == UpdateErrorKind::Cancelled
    }

    pub fn title(&self) -> &'static str {
        match self.kind {
            UpdateErrorKind::Timeout => "连接 GitHub 超时",
            UpdateErrorKind::RateLimited => "GitHub 请求频率受限",
            UpdateErrorKind::Network => "无法连接到 GitHub",
            UpdateErrorKind::Verification => "更新文件校验未通过",
            UpdateErrorKind::Permission => "当前目录没有写入权限",
            UpdateErrorKind::Cancelled => "已取消更新",
            UpdateErrorKind::Other => "更新检查未完成",
        }
    }
}

/// 后台更新进度（原子字节数 + 当前阶段描述）。
#[derive(Debug)]
pub struct UpdateProgress {
    downloaded: AtomicU64,
    total: AtomicU64,
    stage: Mutex<String>,
}

impl Default for UpdateProgress {
    fn default() -> Self {
        Self {
            downloaded: AtomicU64::new(0),
            total: AtomicU64::new(0),
            stage: Mutex::new("正在准备更新…".to_string()),
        }
    }
}

impl UpdateProgress {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set_stage(&self, text: impl Into<String>) {
        if let Ok(mut guard) = self.stage.lock() {
            *guard = text.into();
        }
    }

    pub fn set_total(&self, total: u64) {
        self.total.store(total, Ordering::Relaxed);
    }

    pub fn add_downloaded(&self, bytes: u64) {
        self.downloaded.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> (u64, u64, String) {
        let downloaded = self.downloaded.load(Ordering::Relaxed);
        let total = self.total.load(Ordering::Relaxed);
        let stage = self
            .stage
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| "正在更新…".to_string());
        (downloaded, total, stage)
    }
}

/// 用默认浏览器打开网址（Windows 下使用 explorer，不会闪现命令行黑框）。
pub fn open_url_in_browser(url: &str) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(url).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

/// 程序启动时清理上次自更新残留的 `.old` / `.new` 临时文件（仅限同目录当前可执行文件）。
pub fn cleanup_old_binary() {
    let Ok(current) = std::env::current_exe() else {
        return;
    };
    cleanup_sidecar_files(&current);
}

fn cleanup_sidecar_files(current_exe: &Path) {
    let _ = std::fs::remove_file(sidecar_path(current_exe, "old"));
    let _ = std::fs::remove_file(sidecar_path(current_exe, "new"));
}

fn sidecar_path(exe: &Path, suffix: &str) -> PathBuf {
    let mut os = exe.as_os_str().to_os_string();
    os.push(".");
    os.push(suffix);
    PathBuf::from(os)
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

/// 生成 GitHub 访问代理候选链：
/// - 显式填了代理地址 → 仅使用该代理；
/// - 显式选了“不使用代理 (`none`)” → 仅直连；
/// - 默认“跟随系统 (`system`)”：
///   - 若系统代理已启用，优先走系统代理，失败回退直连（兼容关了代理软件忘关开关的情形）；
///   - 若系统代理未勾选（`ProxyEnable = 0`），先快速尝试直连，超时/失败时自动回退注册表中登记的本机代理端口。
pub fn github_proxy_candidates(proxy_text: &str) -> Vec<Option<String>> {
    let trimmed = proxy_text.trim();
    if trimmed.eq_ignore_ascii_case(config::PROXY_NONE) {
        return vec![None];
    }

    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case(config::PROXY_SYSTEM) {
        if let ProxySetting::Url(url) = resolve_proxy(trimmed) {
            return vec![Some(url)];
        }
    }

    match resolve_proxy(config::PROXY_SYSTEM) {
        ProxySetting::Url(active_url) => vec![Some(active_url), None],
        ProxySetting::None => {
            if let Some(configured) = detect_configured_windows_proxy() {
                vec![None, Some(configured)]
            } else {
                vec![None]
            }
        }
    }
}

fn build_github_client(
    proxy_url: Option<&str>,
    connect_timeout: Duration,
    request_timeout: Option<Duration>,
    follow_redirects: bool,
) -> Result<Client, UpdateError> {
    let mut headers = HeaderMap::new();
    let ua = format!("{}/{}", config::APP_NAME, config::APP_VERSION);
    if let Ok(val) = HeaderValue::from_str(&ua) {
        headers.insert(USER_AGENT, val);
    }
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/vnd.github+json"),
    );

    let redirect_policy = if follow_redirects {
        reqwest::redirect::Policy::limited(10)
    } else {
        reqwest::redirect::Policy::none()
    };

    let mut builder = Client::builder()
        .default_headers(headers)
        .tcp_nodelay(true)
        .connect_timeout(connect_timeout)
        .redirect(redirect_policy);

    if let Some(total) = request_timeout {
        builder = builder.timeout(total);
    }

    match proxy_url {
        Some(url) => {
            let proxy = reqwest::Proxy::all(url)
                .map_err(|e| {
                    UpdateError::new(
                        UpdateErrorKind::Network,
                        format!("代理配置无效 [{url}]：{e}"),
                        RELEASES_PAGE_URL,
                    )
                })?
                .no_proxy(NoProxy::from_string("127.0.0.1,localhost,::1"));
            builder = builder.proxy(proxy);
        }
        None => {
            builder = builder.no_proxy();
        }
    }

    builder.build().map_err(|e| {
        UpdateError::new(
            UpdateErrorKind::Network,
            format!("初始化更新客户端失败：{e}"),
            RELEASES_PAGE_URL,
        )
    })
}

fn map_reqwest_error(err: &reqwest::Error, proxy_text: &str, release_url: &str) -> UpdateError {
    let hint = if proxy_text.trim().eq_ignore_ascii_case(config::PROXY_NONE) {
        if let Some(configured) = detect_configured_windows_proxy() {
            format!("（检测到本机配置过代理 {configured}，可在“网络与高级配置”中切换为“跟随系统”后重试）")
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    if err.is_timeout() {
        UpdateError::new(
            UpdateErrorKind::Timeout,
            format!(
                "连接 GitHub 超时{hint}。你可以在左侧“网络与高级配置”中填写可用代理，或直接点击下方按钮打开 Release 页面手动下载。"
            ),
            release_url,
        )
    } else if err.is_connect() {
        UpdateError::new(
            UpdateErrorKind::Network,
            format!(
                "无法连接到 GitHub（网络受阻或本地代理未启动）{hint}。请检查网络/代理设置，或直接通过浏览器打开 Release 页面查看。"
            ),
            release_url,
        )
    } else {
        UpdateError::new(
            UpdateErrorKind::Network,
            format!("请求 GitHub 失败：{err}"),
            release_url,
        )
    }
}

fn map_status_error(
    status: StatusCode,
    _headers: &HeaderMap,
    release_url: &str,
) -> Option<UpdateError> {
    if status.is_success() {
        return None;
    }

    if matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::FORBIDDEN
    ) {
        return Some(UpdateError::new(
            UpdateErrorKind::RateLimited,
            "当前 IP 对 GitHub API 的匿名请求已达到每小时上限（限流）。你可以稍后再试，或直接打开浏览器前往 Release 页面下载。",
            release_url,
        ));
    }

    Some(UpdateError::new(
        UpdateErrorKind::Other,
        format!("GitHub 返回异常状态码：HTTP {}", status.as_u16()),
        release_url,
    ))
}

/// 从 `Location: https://github.com/.../releases/tag/v2.1.0` 中提取 tag 名（如 `"v2.1.0"`）。
pub fn extract_tag_from_redirect_location(location: &str) -> Option<String> {
    let marker = "/releases/tag/";
    let pos = location.find(marker)?;
    let rest = &location[pos + marker.len()..];
    let tag = rest.split(['?', '#', '/']).next()?.trim();
    if tag.is_empty() {
        None
    } else {
        Some(tag.to_string())
    }
}

/// 当 `api.github.com` 遭遇 403 限流、但网页 `302` 已探知新版本 tag 时，按官方固定资产命名规则构造直下信息。
pub fn fallback_release_from_tag(tag: &str, effective_proxy: Option<String>) -> ReleaseInfo {
    let version = normalize_version_text(tag);
    let html_url = format!("https://github.com/{GITHUB_OWNER}/{GITHUB_REPO}/releases/tag/{tag}");
    let download_base =
        format!("https://github.com/{GITHUB_OWNER}/{GITHUB_REPO}/releases/download/{tag}");
    ReleaseInfo {
        version,
        tag_name: tag.to_string(),
        html_url,
        published_date: None,
        body: "（当前网络对 GitHub API 匿名请求触发频率限制，已自动切换直连资产通道；详细改动可点击“打开 Release 页”查看，后台更新仍会完整执行 SHA-256 安全校验。）".to_string(),
        asset_name: Some(EXE_ASSET_NAME.to_string()),
        asset_url: Some(format!("{download_base}/{EXE_ASSET_NAME}")),
        asset_kind: Some(UpdateAssetKind::Executable),
        asset_size: 0,
        asset_digest_sha256: None,
        checksums_url: Some(format!("{download_base}/{CHECKSUMS_ASSET_NAME}")),
        effective_proxy,
    }
}

/// 查询 GitHub 最新正式 Release（阻塞调用，应在后台线程执行）。
pub fn check_latest(proxy_text: &str) -> Result<CheckOutcome, UpdateError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| {
            UpdateError::new(
                UpdateErrorKind::Other,
                format!("创建更新检查运行时失败：{e}"),
                RELEASES_PAGE_URL,
            )
        })?;

    runtime.block_on(check_latest_with_fallback(config::APP_VERSION, proxy_text))
}

async fn check_latest_with_fallback(
    current_version: &str,
    proxy_text: &str,
) -> Result<CheckOutcome, UpdateError> {
    let candidates = github_proxy_candidates(proxy_text);
    let total_candidates = candidates.len();
    let mut last_err: Option<UpdateError> = None;

    for (idx, candidate) in candidates.into_iter().enumerate() {
        let has_backup = idx + 1 < total_candidates;
        // 如果当前是无代理直连且后面有本机代理端口可回退，直连只探 2.2s 快速切过去，避免干等 12s
        let (conn_timeout, req_timeout) = if candidate.is_none() && has_backup {
            (DIRECT_PROBE_TIMEOUT, Duration::from_millis(2800))
        } else {
            (Duration::from_secs(6), Duration::from_secs(10))
        };

        match check_latest_on_channel(
            current_version,
            proxy_text,
            candidate.as_deref(),
            conn_timeout,
            req_timeout,
        )
        .await
        {
            Ok(mut outcome) => {
                if let CheckOutcome::Available(info) = &mut outcome {
                    info.effective_proxy = candidate;
                }
                return Ok(outcome);
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| {
        UpdateError::new(
            UpdateErrorKind::Network,
            "无法连接到 GitHub 检查更新。",
            RELEASES_PAGE_URL,
        )
    }))
}

async fn check_latest_on_channel(
    current_version: &str,
    proxy_text: &str,
    proxy_url: Option<&str>,
    conn_timeout: Duration,
    req_timeout: Duration,
) -> Result<CheckOutcome, UpdateError> {
    // 第一步：通过网页端 `/releases/latest` 302 Location 零配额快速探测最新 tag
    let mut web_tag: Option<String> = None;
    if let Ok(no_redir_client) =
        build_github_client(proxy_url, conn_timeout, Some(req_timeout), false)
    {
        if let Ok(resp) = no_redir_client.get(LATEST_RELEASE_WEB_URL).send().await {
            if resp.status() == StatusCode::NOT_FOUND {
                return Ok(CheckOutcome::UpToDate {
                    current: current_version.to_string(),
                });
            }
            if resp.status().is_redirection() {
                if let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()) {
                    if loc.ends_with("/releases") || loc.ends_with("/releases/") {
                        // 仓库尚无任何正式 Release 时 GitHub 会 302 回 `/releases`
                        return Ok(CheckOutcome::UpToDate {
                            current: current_version.to_string(),
                        });
                    }
                    if let Some(tag) = extract_tag_from_redirect_location(loc) {
                        let remote_ver = normalize_version_text(&tag);
                        if !is_newer_version(&remote_ver, current_version) {
                            // 已是最新！全程零消耗 api.github.com 配额
                            return Ok(CheckOutcome::UpToDate {
                                current: current_version.to_string(),
                            });
                        }
                        web_tag = Some(tag);
                    }
                }
            }
        }
    }

    // 第二步：仅在发现新版本（或网页 302 未取到 tag）时请求 REST API 获取详细更新说明与资产摘要
    let api_client = build_github_client(proxy_url, conn_timeout, Some(req_timeout), true)?;
    let resp = match api_client.get(LATEST_RELEASE_API_URL).send().await {
        Ok(r) => r,
        Err(err) => {
            if let Some(tag) = web_tag {
                return Ok(CheckOutcome::Available(Box::new(
                    fallback_release_from_tag(&tag, proxy_url.map(str::to_string)),
                )));
            }
            return Err(map_reqwest_error(&err, proxy_text, RELEASES_PAGE_URL));
        }
    };

    if resp.status() == StatusCode::NOT_FOUND {
        return Ok(CheckOutcome::UpToDate {
            current: current_version.to_string(),
        });
    }
    if let Some(err) = map_status_error(resp.status(), resp.headers(), RELEASES_PAGE_URL) {
        // 如果 API 被 403 限流，但第一步网页重定向已经确认有新版本 tag，则无缝启用固定资产直连兜底！
        if let Some(tag) = web_tag {
            return Ok(CheckOutcome::Available(Box::new(
                fallback_release_from_tag(&tag, proxy_url.map(str::to_string)),
            )));
        }
        return Err(err);
    }

    let text = resp
        .text()
        .await
        .map_err(|e| map_reqwest_error(&e, proxy_text, RELEASES_PAGE_URL))?;
    parse_release_check(&text, current_version)
}

pub fn parse_release_check(
    json_text: &str,
    current_version: &str,
) -> Result<CheckOutcome, UpdateError> {
    let release: GithubRelease = serde_json::from_str(json_text).map_err(|e| {
        UpdateError::new(
            UpdateErrorKind::Other,
            format!("解析 GitHub Release 信息失败：{e}"),
            RELEASES_PAGE_URL,
        )
    })?;

    if release.draft || release.prerelease {
        return Ok(CheckOutcome::UpToDate {
            current: current_version.to_string(),
        });
    }

    let remote_ver = normalize_version_text(&release.tag_name);
    if !is_newer_version(&remote_ver, current_version) {
        return Ok(CheckOutcome::UpToDate {
            current: current_version.to_string(),
        });
    }

    let html_url = if release.html_url.trim().is_empty() {
        RELEASES_PAGE_URL.to_string()
    } else {
        release.html_url
    };

    let published_date = release
        .published_at
        .as_deref()
        .and_then(|s| s.split('T').next())
        .filter(|d| d.len() == 10)
        .map(str::to_string);

    let checksums_url = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(CHECKSUMS_ASSET_NAME))
        .map(|a| a.browser_download_url.clone());

    let chosen = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(EXE_ASSET_NAME))
        .map(|a| (a, UpdateAssetKind::Executable))
        .or_else(|| {
            release
                .assets
                .iter()
                .find(|a| {
                    let lower = a.name.to_ascii_lowercase();
                    lower.ends_with(".zip") && lower.contains("windows")
                })
                .map(|a| (a, UpdateAssetKind::ZipArchive))
        });

    let (asset_name, asset_url, asset_kind, asset_size, asset_digest_sha256) = match chosen {
        Some((asset, kind)) => (
            Some(asset.name.clone()),
            Some(asset.browser_download_url.clone()),
            Some(kind),
            asset.size,
            asset.digest.as_deref().and_then(parse_sha256_digest),
        ),
        None => (None, None, None, 0, None),
    };

    Ok(CheckOutcome::Available(Box::new(ReleaseInfo {
        version: remote_ver,
        tag_name: release.tag_name,
        html_url,
        published_date,
        body: release.body.unwrap_or_default().trim().to_string(),
        asset_name,
        asset_url,
        asset_kind,
        asset_size,
        asset_digest_sha256,
        checksums_url,
        effective_proxy: None,
    })))
}

/// 后台下载更新包（支持 `StopFlag` 随时中断）、强制校验 SHA-256、安全替换当前 EXE 并无黑框拉起新进程。
pub fn download_and_apply(
    release: &ReleaseInfo,
    proxy_text: &str,
    progress: &Arc<UpdateProgress>,
    stop: &StopFlag,
) -> Result<PathBuf, UpdateError> {
    if stop.is_stopped() {
        return Err(UpdateError::cancelled());
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| {
            UpdateError::new(
                UpdateErrorKind::Other,
                format!("创建更新下载运行时失败：{e}"),
                &release.html_url,
            )
        })?;

    let exe_bytes = runtime.block_on(download_and_verify_exe_bytes(
        release, proxy_text, progress, stop,
    ))?;

    if stop.is_stopped() {
        return Err(UpdateError::cancelled());
    }

    progress.set_stage("正在替换程序并准备重启…");
    let current_exe = std::env::current_exe().map_err(|e| {
        UpdateError::new(
            UpdateErrorKind::Permission,
            format!("无法定位当前程序路径：{e}"),
            &release.html_url,
        )
    })?;

    let new_exe = sidecar_path(&current_exe, "new");
    if let Err(err) = std::fs::write(&new_exe, &exe_bytes) {
        return Err(UpdateError::new(
            UpdateErrorKind::Permission,
            format!("无法在当前目录写入更新文件（可能需要管理员权限或目录只读）：{err}"),
            &release.html_url,
        ));
    }

    if let Err(err) = replace_binary_safely(&current_exe, &new_exe) {
        let _ = std::fs::remove_file(&new_exe);
        return Err(UpdateError::new(
            UpdateErrorKind::Permission,
            format!("无法替换当前可执行文件：{err}。你可以点击下方按钮前往 Release 页面手动替换。"),
            &release.html_url,
        ));
    }

    if let Err(err) = spawn_updated_process(&current_exe) {
        return Err(UpdateError::new(
            UpdateErrorKind::Other,
            format!("程序已更新完成，但自动重启失败：{err}。请手动重新双击打开程序。"),
            &release.html_url,
        ));
    }

    Ok(current_exe)
}

async fn download_and_verify_exe_bytes(
    release: &ReleaseInfo,
    proxy_text: &str,
    progress: &Arc<UpdateProgress>,
    stop: &StopFlag,
) -> Result<Vec<u8>, UpdateError> {
    let (Some(asset_name), Some(asset_url), Some(asset_kind)) = (
        release.asset_name.as_deref(),
        release.asset_url.as_deref(),
        release.asset_kind,
    ) else {
        return Err(UpdateError::new(
            UpdateErrorKind::Other,
            "该版本发布页未提供可直接下载的 Windows 程序资产，请打开浏览器前往 Release 页面手动获取。",
            &release.html_url,
        ));
    };

    // 优先使用检查阶段已验证连通的代理通道，其次按候选链回退
    let mut channels: Vec<Option<String>> = Vec::new();
    if let Some(effective) = &release.effective_proxy {
        channels.push(Some(effective.clone()));
    }
    for cand in github_proxy_candidates(proxy_text) {
        if !channels.contains(&cand) {
            channels.push(cand);
        }
    }

    let mut last_err: Option<UpdateError> = None;
    for channel in channels {
        if stop.is_stopped() {
            return Err(UpdateError::cancelled());
        }
        match download_on_channel(
            release,
            asset_name,
            asset_url,
            asset_kind,
            proxy_text,
            channel.as_deref(),
            progress,
            stop,
        )
        .await
        {
            Ok(bytes) => return Ok(bytes),
            Err(err) if err.is_cancelled() => return Err(err),
            Err(err) => {
                // 若是 SHA-256 校验错误则无需换通道重试，直接中止报警
                if err.kind == UpdateErrorKind::Verification {
                    return Err(err);
                }
                last_err = Some(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| {
        UpdateError::new(
            UpdateErrorKind::Network,
            "更新包下载失败，请前往 Release 页面手动下载。",
            &release.html_url,
        )
    }))
}

#[allow(clippy::too_many_arguments)]
async fn download_on_channel(
    release: &ReleaseInfo,
    asset_name: &str,
    asset_url: &str,
    asset_kind: UpdateAssetKind,
    proxy_text: &str,
    proxy_url: Option<&str>,
    progress: &Arc<UpdateProgress>,
    stop: &StopFlag,
) -> Result<Vec<u8>, UpdateError> {
    // 不设死 180 秒总超时，避免慢速网络下载到 99% 被切断；改用连接超时 + 逐块 20 秒无数据空闲超时
    let client = build_github_client(proxy_url, Duration::from_secs(8), None, true)?;

    // 1. 获取期望的 SHA-256（优先 API digest，其次同 Release 的 SHA256SUMS.txt）
    progress.set_stage("正在获取 SHA-256 校验信息…");
    let expected_sha256 = match &release.asset_digest_sha256 {
        Some(hash) => hash.clone(),
        None => {
            let Some(sums_url) = release.checksums_url.as_deref() else {
                return Err(UpdateError::new(
                    UpdateErrorKind::Verification,
                    "未找到该版本的 SHA-256 校验信息（SHA256SUMS.txt）。为保障安全，已取消自动替换，请前往 Release 页面手动下载。",
                    &release.html_url,
                ));
            };
            let sums_resp = tokio::select! {
                biased;
                _ = stop.cancelled() => return Err(UpdateError::cancelled()),
                res = tokio::time::timeout(Duration::from_secs(15), client.get(sums_url).send()) => {
                    res.map_err(|_| UpdateError::new(UpdateErrorKind::Timeout, "获取 SHA256SUMS.txt 超时。", &release.html_url))?
                       .map_err(|e| map_reqwest_error(&e, proxy_text, &release.html_url))?
                }
            };
            if let Some(err) =
                map_status_error(sums_resp.status(), sums_resp.headers(), &release.html_url)
            {
                return Err(err);
            }
            let sums_text = tokio::select! {
                biased;
                _ = stop.cancelled() => return Err(UpdateError::cancelled()),
                res = tokio::time::timeout(Duration::from_secs(15), sums_resp.text()) => {
                    res.map_err(|_| UpdateError::new(UpdateErrorKind::Timeout, "读取 SHA256SUMS.txt 超时。", &release.html_url))?
                       .map_err(|e| map_reqwest_error(&e, proxy_text, &release.html_url))?
                }
            };
            parse_sha256sums(&sums_text, asset_name).ok_or_else(|| {
                UpdateError::new(
                    UpdateErrorKind::Verification,
                    format!("SHA256SUMS.txt 中未找到 {asset_name} 的校验值，已取消自动替换。"),
                    &release.html_url,
                )
            })?
        }
    };

    // 2. 流式下载更新包（重置当前已下载计数，防止通道切换后累加翻倍）
    progress.downloaded.store(0, Ordering::Relaxed);
    progress.set_stage(format!("正在后台下载 {asset_name}…"));

    let mut resp = tokio::select! {
        biased;
        _ = stop.cancelled() => return Err(UpdateError::cancelled()),
        res = tokio::time::timeout(Duration::from_secs(15), client.get(asset_url).send()) => {
            res.map_err(|_| UpdateError::new(UpdateErrorKind::Timeout, "连接 GitHub 下载服务器超时。", &release.html_url))?
               .map_err(|e| map_reqwest_error(&e, proxy_text, &release.html_url))?
        }
    };
    if let Some(err) = map_status_error(resp.status(), resp.headers(), &release.html_url) {
        return Err(err);
    }

    let total = resp.content_length().unwrap_or(release.asset_size);
    progress.set_total(total);

    let mut payload = Vec::with_capacity(total.min(MAX_EXTRACTED_EXE_BYTES) as usize);
    let mut hasher = Sha256::new();

    loop {
        let next_chunk = tokio::select! {
            biased;
            _ = stop.cancelled() => return Err(UpdateError::cancelled()),
            timed = tokio::time::timeout(CHUNK_IDLE_TIMEOUT, resp.chunk()) => {
                match timed {
                    Ok(res) => res.map_err(|e| map_reqwest_error(&e, proxy_text, &release.html_url))?,
                    Err(_) => return Err(UpdateError::new(
                        UpdateErrorKind::Timeout,
                        "下载更新包途中超过 20 秒无数据响应（网络中断或被限速），可配置代理后重试或打开 Release 页面下载。",
                        &release.html_url,
                    )),
                }
            }
        };
        let Some(chunk) = next_chunk else { break };
        if (payload.len() + chunk.len()) as u64 > MAX_EXTRACTED_EXE_BYTES {
            return Err(UpdateError::new(
                UpdateErrorKind::Verification,
                "更新文件体积超出安全上限（64 MB），已中止下载。",
                &release.html_url,
            ));
        }
        hasher.update(&chunk);
        payload.extend_from_slice(&chunk);
        progress.add_downloaded(chunk.len() as u64);
    }

    if stop.is_stopped() {
        return Err(UpdateError::cancelled());
    }

    // 3. 强制比对 SHA-256
    progress.set_stage("正在校验文件完整性（SHA-256）…");
    let actual_sha256 = hasher.finalize_hex();
    if !actual_sha256.eq_ignore_ascii_case(&expected_sha256) {
        return Err(UpdateError::new(
            UpdateErrorKind::Verification,
            format!(
                "下载文件 SHA-256 校验不一致，已自动丢弃（期望 {}…，实际 {}…）。",
                &expected_sha256[..12.min(expected_sha256.len())],
                &actual_sha256[..12.min(actual_sha256.len())]
            ),
            &release.html_url,
        ));
    }

    // 4. 若下载的是 ZIP，则从中提取主程序 EXE
    let exe_bytes = match asset_kind {
        UpdateAssetKind::Executable => payload,
        UpdateAssetKind::ZipArchive => {
            progress.set_stage("正在从压缩包提取新版主程序…");
            extract_exe_from_zip(&payload).map_err(|msg| {
                UpdateError::new(UpdateErrorKind::Verification, msg, &release.html_url)
            })?
        }
    };

    // 5. 基本 PE 头校验（Windows EXE 必须以 "MZ" 开头）
    if exe_bytes.len() < 4096 || &exe_bytes[..2] != b"MZ" {
        return Err(UpdateError::new(
            UpdateErrorKind::Verification,
            "提取出的更新文件不是有效的 Windows 可执行程序，已中止替换。",
            &release.html_url,
        ));
    }

    Ok(exe_bytes)
}

/// Windows 原子重命名替换：先将运行中程序改为 `.old`，再将 `.new` 改名为正式路径；失败自动回滚。
pub fn replace_binary_safely(current_exe: &Path, new_exe: &Path) -> std::io::Result<()> {
    let old_exe = sidecar_path(current_exe, "old");
    if old_exe.exists() {
        let _ = std::fs::remove_file(&old_exe);
    }
    std::fs::rename(current_exe, &old_exe)?;
    if let Err(err) = std::fs::rename(new_exe, current_exe) {
        let _ = std::fs::rename(&old_exe, current_exe);
        return Err(err);
    }
    Ok(())
}

fn spawn_updated_process(exe: &Path) -> std::io::Result<()> {
    let mut cmd = std::process::Command::new(exe);
    if let Some(dir) = exe.parent() {
        cmd.current_dir(dir);
    }
    cmd.spawn()?;
    Ok(())
}

pub fn normalize_version_text(text: &str) -> String {
    text.trim()
        .trim_start_matches(['v', 'V'])
        .trim()
        .to_string()
}

pub fn parse_semver_tuple(text: &str) -> Option<(u64, u64, u64)> {
    let clean = normalize_version_text(text);
    let core = clean.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch))
}

pub fn is_newer_version(remote: &str, current: &str) -> bool {
    match (parse_semver_tuple(remote), parse_semver_tuple(current)) {
        (Some(r), Some(c)) => r > c,
        _ => false,
    }
}

fn parse_sha256_digest(digest: &str) -> Option<String> {
    let hex = digest
        .trim()
        .strip_prefix("sha256:")
        .or_else(|| digest.trim().strip_prefix("SHA256:"))?;
    is_valid_sha256_hex(hex).then(|| hex.to_ascii_lowercase())
}

fn is_valid_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 解析 `SHA256SUMS.txt`（兼容 UTF-8 BOM、双空格/` *` 分隔及路径前缀）。
pub fn parse_sha256sums(content: &str, target_filename: &str) -> Option<String> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let hash = parts.next()?.trim();
        let rest = parts.next()?.trim().trim_start_matches('*');
        if !is_valid_sha256_hex(hash) {
            continue;
        }
        let file_name = Path::new(rest)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(rest);
        if file_name.eq_ignore_ascii_case(target_filename) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// 轻量 ZIP 读取器：从标准 PKZIP 归档中提取 `JMComic-Downloader-GUI.exe`（支持 Stored 与 Deflate，带解压容量上限保护）。
pub fn extract_exe_from_zip(zip_bytes: &[u8]) -> Result<Vec<u8>, String> {
    const EOCD_SIG: u32 = 0x0605_4b50;
    const CD_SIG: u32 = 0x0201_4b50;
    const LFH_SIG: u32 = 0x0403_4b50;

    if zip_bytes.len() < 22 {
        return Err("ZIP 归档数据不完整".to_string());
    }

    let search_start = zip_bytes.len().saturating_sub(22 + 65_535);
    let mut eocd_pos = None;
    for pos in (search_start..=zip_bytes.len() - 22).rev() {
        if read_u32_le(zip_bytes, pos) == Some(EOCD_SIG) {
            eocd_pos = Some(pos);
            break;
        }
    }
    let eocd = eocd_pos.ok_or_else(|| "无法定位 ZIP 结尾目录记录".to_string())?;
    let total_entries = read_u16_le(zip_bytes, eocd + 10).unwrap_or(0) as usize;
    let cd_offset = read_u32_le(zip_bytes, eocd + 16).unwrap_or(0) as usize;

    let mut cursor = cd_offset;
    for _ in 0..total_entries {
        if read_u32_le(zip_bytes, cursor) != Some(CD_SIG) {
            break;
        }
        let method = read_u16_le(zip_bytes, cursor + 10).ok_or("ZIP 目录记录损坏")?;
        let comp_size = read_u32_le(zip_bytes, cursor + 20).ok_or("ZIP 目录记录损坏")? as usize;
        let name_len = read_u16_le(zip_bytes, cursor + 28).ok_or("ZIP 目录记录损坏")? as usize;
        let extra_len = read_u16_le(zip_bytes, cursor + 30).ok_or("ZIP 目录记录损坏")? as usize;
        let comment_len = read_u16_le(zip_bytes, cursor + 32).ok_or("ZIP 目录记录损坏")? as usize;
        let local_offset = read_u32_le(zip_bytes, cursor + 42).ok_or("ZIP 目录记录损坏")? as usize;

        let name_start = cursor + 46;
        let name_end = name_start + name_len;
        if name_end > zip_bytes.len() {
            return Err("ZIP 文件名越界".to_string());
        }
        let name = String::from_utf8_lossy(&zip_bytes[name_start..name_end]);
        let base_name = name.rsplit(['/', '\\']).next().unwrap_or(&name);

        if base_name.eq_ignore_ascii_case(EXE_ASSET_NAME) {
            if read_u32_le(zip_bytes, local_offset) != Some(LFH_SIG) {
                return Err("ZIP 本地文件头损坏".to_string());
            }
            let lfh_name_len =
                read_u16_le(zip_bytes, local_offset + 26).ok_or("ZIP 本地头损坏")? as usize;
            let lfh_extra_len =
                read_u16_le(zip_bytes, local_offset + 28).ok_or("ZIP 本地头损坏")? as usize;
            let data_start = local_offset + 30 + lfh_name_len + lfh_extra_len;
            let data_end = data_start
                .checked_add(comp_size)
                .ok_or("ZIP 数据长度溢出")?;
            if data_end > zip_bytes.len() {
                return Err("ZIP 文件数据截断".to_string());
            }
            let raw = &zip_bytes[data_start..data_end];
            return match method {
                0 => {
                    if raw.len() as u64 > MAX_EXTRACTED_EXE_BYTES {
                        return Err("解压文件超出安全容量上限".to_string());
                    }
                    Ok(raw.to_vec())
                }
                8 => {
                    let decoder = DeflateDecoder::new(Cursor::new(raw));
                    let mut limited = decoder.take(MAX_EXTRACTED_EXE_BYTES + 1);
                    let mut out = Vec::new();
                    limited
                        .read_to_end(&mut out)
                        .map_err(|e| format!("解压更新包失败：{e}"))?;
                    if out.len() as u64 > MAX_EXTRACTED_EXE_BYTES {
                        return Err("解压后的文件体积超出安全上限（64 MB）".to_string());
                    }
                    Ok(out)
                }
                other => Err(format!("不支持的 ZIP 压缩方式：{other}")),
            };
        }

        cursor = name_end + extra_len + comment_len;
    }

    Err(format!("更新压缩包中未找到 {EXE_ASSET_NAME}"))
}

fn read_u16_le(data: &[u8], offset: usize) -> Option<u16> {
    let bytes: [u8; 2] = data.get(offset..offset + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    let bytes: [u8; 4] = data.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

/// 标准 FIPS 180-4 SHA-256 实现（零外部依赖）。
pub struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_len: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    pub fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buffer: [0u8; 64],
            buffer_len: 0,
            total_len: 0,
        }
    }

    pub fn update(&mut self, mut input: &[u8]) {
        self.total_len = self.total_len.wrapping_add(input.len() as u64);
        if self.buffer_len > 0 {
            let need = 64 - self.buffer_len;
            if input.len() < need {
                self.buffer[self.buffer_len..self.buffer_len + input.len()].copy_from_slice(input);
                self.buffer_len += input.len();
                return;
            }
            self.buffer[self.buffer_len..64].copy_from_slice(&input[..need]);
            let block = self.buffer;
            self.compress(&block);
            self.buffer_len = 0;
            input = &input[need..];
        }

        let mut chunks = input.chunks_exact(64);
        for chunk in &mut chunks {
            let mut block = [0u8; 64];
            block.copy_from_slice(chunk);
            self.compress(&block);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            self.buffer[..rem.len()].copy_from_slice(rem);
            self.buffer_len = rem.len();
        }
    }

    pub fn finalize_hex(mut self) -> String {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        if self.buffer_len > 56 {
            let zeros = [0u8; 64];
            let pad = 64 - self.buffer_len;
            self.update(&zeros[..pad]);
        }
        let zeros = [0u8; 56];
        let pad = 56 - self.buffer_len;
        if pad > 0 {
            self.update(&zeros[..pad]);
        }
        self.update(&bit_len.to_be_bytes());

        let mut out = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write;
            let _ = write!(&mut out, "{word:08x}");
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&k_i, &w_i) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k_i)
                .wrapping_add(w_i);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    use std::io::Write;

    #[test]
    fn sha256_matches_nist_vectors() {
        let mut empty = Sha256::new();
        empty.update(b"");
        assert_eq!(
            empty.finalize_hex(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        let mut abc = Sha256::new();
        abc.update(b"abc");
        assert_eq!(
            abc.finalize_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let mut multi = Sha256::new();
        multi.update(b"abcdbcdecdefdefgefghfghighij");
        multi.update(b"hijkijkljklmklmnlmnomnopnopq");
        assert_eq!(
            multi.finalize_hex(),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn extracts_tag_from_github_redirect_and_builds_fallback() {
        let loc = "https://github.com/keylight-leo86/JMComic-Downloader-GUI/releases/tag/v2.3.0";
        assert_eq!(
            extract_tag_from_redirect_location(loc).as_deref(),
            Some("v2.3.0")
        );
        assert_eq!(
            extract_tag_from_redirect_location("https://github.com/foo/bar/releases"),
            None
        );

        let info = fallback_release_from_tag("v2.3.0", Some("http://127.0.0.1:12000".into()));
        assert_eq!(info.version, "2.3.0");
        assert_eq!(
            info.asset_url.as_deref(),
            Some("https://github.com/keylight-leo86/JMComic-Downloader-GUI/releases/download/v2.3.0/JMComic-Downloader-GUI.exe")
        );
        assert_eq!(
            info.checksums_url.as_deref(),
            Some("https://github.com/keylight-leo86/JMComic-Downloader-GUI/releases/download/v2.3.0/SHA256SUMS.txt")
        );
        assert_eq!(
            info.effective_proxy.as_deref(),
            Some("http://127.0.0.1:12000")
        );
    }

    #[test]
    fn compares_semver_versions() {
        assert!(is_newer_version("v2.2.0", "2.1.0"));
        assert!(is_newer_version("2.10.0", "2.2.0"));
        assert!(is_newer_version("2.1.1", "2.1.0"));
        assert!(!is_newer_version("v2.1.0", "2.1.0"));
        assert!(!is_newer_version("2.0.9", "2.1.0"));
    }

    #[test]
    fn parses_sha256sums_with_bom_and_star() {
        let text = "\u{feff}aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  JMComic-Downloader-GUI.exe\r\nbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb *JMComic-Downloader-GUI-2.2.0-Windows-x64.zip\r\n";
        assert_eq!(
            parse_sha256sums(text, "JMComic-Downloader-GUI.exe").as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(
            parse_sha256sums(text, "JMComic-Downloader-GUI-2.2.0-Windows-x64.zip").as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert_eq!(parse_sha256sums(text, "missing.exe"), None);
    }

    #[test]
    fn parses_github_release_prefers_exe_and_parses_date() {
        let with_exe = r#"{
            "tag_name": "v2.2.0",
            "published_at": "2026-12-15T08:30:00Z",
            "html_url": "https://github.com/keylight-leo86/JMComic-Downloader-GUI/releases/tag/v2.2.0",
            "body": "修复若干问题",
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": "JMComic-Downloader-GUI-2.2.0-Windows-x64.zip",
                    "browser_download_url": "https://example.com/app.zip",
                    "size": 5000000
                },
                {
                    "name": "JMComic-Downloader-GUI.exe",
                    "browser_download_url": "https://example.com/app.exe",
                    "size": 12000000,
                    "digest": "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": "https://example.com/SHA256SUMS.txt",
                    "size": 200
                }
            ]
        }"#;
        let CheckOutcome::Available(info) = parse_release_check(with_exe, "2.1.0").unwrap() else {
            panic!("expected available release");
        };
        assert_eq!(info.version, "2.2.0");
        assert_eq!(info.published_date.as_deref(), Some("2026-12-15"));
        assert_eq!(info.asset_kind, Some(UpdateAssetKind::Executable));
        assert_eq!(
            info.asset_digest_sha256.as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
    }

    fn build_minimal_zip(name: &str, data: &[u8], deflate: bool) -> Vec<u8> {
        let compressed = if deflate {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(data).unwrap();
            enc.finish().unwrap()
        } else {
            data.to_vec()
        };
        let method: u16 = if deflate { 8 } else { 0 };
        let mut out = Vec::new();
        let lfh_offset = out.len() as u32;
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&compressed);

        let cd_offset = out.len() as u32;
        out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&lfh_offset.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        let cd_size = (out.len() as u32) - cd_offset;

        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn extracts_exe_from_deflated_zip() {
        let payload = b"MZ-fake-pe-payload-for-test-1234567890";
        let zip = build_minimal_zip("JMComic-Downloader-GUI.exe", payload, true);
        let extracted = extract_exe_from_zip(&zip).expect("extract exe");
        assert_eq!(extracted, payload);
    }

    #[test]
    fn safely_replaces_and_cleans_up_sidecar() {
        let dir = std::env::temp_dir().join(format!("jm_update_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let current = dir.join("app.exe");
        let new_file = sidecar_path(&current, "new");
        std::fs::write(&current, b"old-bin").unwrap();
        std::fs::write(&new_file, b"new-bin").unwrap();

        replace_binary_safely(&current, &new_file).unwrap();
        assert_eq!(std::fs::read(&current).unwrap(), b"new-bin");
        assert!(sidecar_path(&current, "old").exists());

        cleanup_sidecar_files(&current);
        assert!(!sidecar_path(&current, "old").exists());
        assert!(!sidecar_path(&current, "new").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
