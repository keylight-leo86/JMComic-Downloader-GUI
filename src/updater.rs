//! 版本检查与后台安全自更新：
//! - 查询 GitHub Releases API 获取最新正式版（复用软件代理设置）；
//! - 区分超时 / 限流 / 网络异常，便于界面给出友好无声提示与浏览器兜底；
//! - 支持直接下载裸 EXE，也兼容从官方 Windows-x64 ZIP 发布包提取 EXE；
//! - 强制校验 SHA-256（优先 API `digest`，回退同 Release 的 `SHA256SUMS.txt`）；
//! - Windows 下采用重命名原子替换（`current -> .old`, `.new -> current`）并无黑框重启。

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use flate2::read::DeflateDecoder;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, USER_AGENT};
use reqwest::{Client, StatusCode};
use serde::Deserialize;

use crate::config;
use crate::http::{resolve_proxy, ProxySetting};

pub const GITHUB_OWNER: &str = "keylight-leo86";
pub const GITHUB_REPO: &str = "JMComic-Downloader-GUI";
pub const RELEASES_PAGE_URL: &str =
    "https://github.com/keylight-leo86/JMComic-Downloader-GUI/releases";
pub const LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/keylight-leo86/JMComic-Downloader-GUI/releases/latest";

const EXE_ASSET_NAME: &str = "JMComic-Downloader-GUI.exe";
const CHECKSUMS_ASSET_NAME: &str = "SHA256SUMS.txt";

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
    pub body: String,
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub asset_kind: Option<UpdateAssetKind>,
    pub asset_size: u64,
    pub asset_digest_sha256: Option<String>,
    pub checksums_url: Option<String>,
}

#[derive(Debug, Clone)]
pub enum CheckOutcome {
    UpToDate { current: String },
    Available(ReleaseInfo),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateErrorKind {
    Timeout,
    RateLimited,
    Network,
    Verification,
    Permission,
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

    pub fn title(&self) -> &'static str {
        match self.kind {
            UpdateErrorKind::Timeout => "连接 GitHub 超时",
            UpdateErrorKind::RateLimited => "GitHub 请求频率受限",
            UpdateErrorKind::Network => "无法连接到 GitHub",
            UpdateErrorKind::Verification => "更新文件校验未通过",
            UpdateErrorKind::Permission => "当前目录没有写入权限",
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

fn build_github_client(proxy_text: &str, timeout: Duration) -> Result<Client, UpdateError> {
    let mut headers = HeaderMap::new();
    let ua = format!("{}/{}", config::APP_NAME, config::APP_VERSION);
    if let Ok(val) = HeaderValue::from_str(&ua) {
        headers.insert(USER_AGENT, val);
    }
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/vnd.github+json"),
    );

    let mut builder = Client::builder()
        .default_headers(headers)
        .connect_timeout(Duration::from_secs(8))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::limited(10));

    if let ProxySetting::Url(url) = resolve_proxy(proxy_text) {
        if let Ok(proxy) = reqwest::Proxy::all(&url) {
            builder = builder.proxy(proxy);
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

fn map_reqwest_error(err: &reqwest::Error, release_url: &str) -> UpdateError {
    if err.is_timeout() {
        UpdateError::new(
            UpdateErrorKind::Timeout,
            "直连 GitHub 超时。你可以在“网络与高级配置”中配置代理，或直接打开浏览器前往 Release 页面下载。",
            release_url,
        )
    } else if err.is_connect() {
        UpdateError::new(
            UpdateErrorKind::Network,
            "无法连接到 GitHub（网络未连接或被阻断）。请检查网络/代理设置，或直接通过浏览器前往 Release 页面查看。",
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
    headers: &HeaderMap,
    release_url: &str,
) -> Option<UpdateError> {
    if status.is_success() {
        return None;
    }
    let remaining_zero = headers
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim() == "0")
        .unwrap_or(false);

    if status == StatusCode::TOO_MANY_REQUESTS
        || (status == StatusCode::FORBIDDEN && remaining_zero)
    {
        return Some(UpdateError::new(
            UpdateErrorKind::RateLimited,
            "当前 IP 对 GitHub API 的匿名请求已达到每小时上限（限流）。你可以稍后再试，或直接打开浏览器前往 Release 页面下载。",
            release_url,
        ));
    }

    if status == StatusCode::FORBIDDEN {
        return Some(UpdateError::new(
            UpdateErrorKind::RateLimited,
            "GitHub 暂时拒绝了本次访问（可能触发了访问频率限制）。建议直接打开浏览器前往 Release 页面查看。",
            release_url,
        ));
    }

    Some(UpdateError::new(
        UpdateErrorKind::Other,
        format!("GitHub 返回异常状态码：HTTP {}", status.as_u16()),
        release_url,
    ))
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

    runtime.block_on(check_latest_async(
        LATEST_RELEASE_API_URL,
        config::APP_VERSION,
        proxy_text,
    ))
}

async fn check_latest_async(
    api_url: &str,
    current_version: &str,
    proxy_text: &str,
) -> Result<CheckOutcome, UpdateError> {
    let client = build_github_client(proxy_text, Duration::from_secs(12))?;
    let resp = client
        .get(api_url)
        .send()
        .await
        .map_err(|e| map_reqwest_error(&e, RELEASES_PAGE_URL))?;

    if resp.status() == StatusCode::NOT_FOUND {
        return Ok(CheckOutcome::UpToDate {
            current: current_version.to_string(),
        });
    }
    if let Some(err) = map_status_error(resp.status(), resp.headers(), RELEASES_PAGE_URL) {
        return Err(err);
    }

    let text = resp
        .text()
        .await
        .map_err(|e| map_reqwest_error(&e, RELEASES_PAGE_URL))?;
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

    let checksums_url = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(CHECKSUMS_ASSET_NAME))
        .map(|a| a.browser_download_url.clone());

    // 优先选择裸 EXE；若 Release 仅上传了 Windows-x64 ZIP，则自动兼容下载 ZIP 并提取 EXE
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

    Ok(CheckOutcome::Available(ReleaseInfo {
        version: remote_ver,
        tag_name: release.tag_name,
        html_url,
        body: release.body.unwrap_or_default().trim().to_string(),
        asset_name,
        asset_url,
        asset_kind,
        asset_size,
        asset_digest_sha256,
        checksums_url,
    }))
}

/// 后台下载更新包、强制校验 SHA-256、安全替换当前 EXE 并无黑框拉起新进程。
pub fn download_and_apply(
    release: &ReleaseInfo,
    proxy_text: &str,
    progress: &Arc<UpdateProgress>,
) -> Result<PathBuf, UpdateError> {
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

    let exe_bytes =
        runtime.block_on(download_and_verify_exe_bytes(release, proxy_text, progress))?;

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

    let client = build_github_client(proxy_text, Duration::from_secs(180))?;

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
            let sums_resp = client
                .get(sums_url)
                .send()
                .await
                .map_err(|e| map_reqwest_error(&e, &release.html_url))?;
            if let Some(err) =
                map_status_error(sums_resp.status(), sums_resp.headers(), &release.html_url)
            {
                return Err(err);
            }
            let sums_text = sums_resp
                .text()
                .await
                .map_err(|e| map_reqwest_error(&e, &release.html_url))?;
            parse_sha256sums(&sums_text, asset_name).ok_or_else(|| {
                UpdateError::new(
                    UpdateErrorKind::Verification,
                    format!("SHA256SUMS.txt 中未找到 {asset_name} 的校验值，已取消自动替换。"),
                    &release.html_url,
                )
            })?
        }
    };

    // 2. 流式下载更新包并实时计算 SHA-256
    progress.set_stage(format!("正在后台下载 {asset_name}…"));
    let mut resp = client
        .get(asset_url)
        .send()
        .await
        .map_err(|e| map_reqwest_error(&e, &release.html_url))?;
    if let Some(err) = map_status_error(resp.status(), resp.headers(), &release.html_url) {
        return Err(err);
    }

    let total = resp.content_length().unwrap_or(release.asset_size);
    progress.set_total(total);

    let mut payload = Vec::with_capacity(total.min(64 * 1024 * 1024) as usize);
    let mut hasher = Sha256::new();

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| map_reqwest_error(&e, &release.html_url))?
    {
        hasher.update(&chunk);
        payload.extend_from_slice(&chunk);
        progress.add_downloaded(chunk.len() as u64);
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

/// 轻量 ZIP 读取器：从标准 PKZIP 归档中提取 `JMComic-Downloader-GUI.exe`（支持 Stored 与 Deflate）。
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
                0 => Ok(raw.to_vec()),
                8 => {
                    let mut decoder = DeflateDecoder::new(Cursor::new(raw));
                    let mut out = Vec::new();
                    decoder
                        .read_to_end(&mut out)
                        .map_err(|e| format!("解压更新包失败：{e}"))?;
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
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(w[i]);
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
    fn parses_github_release_prefers_exe_and_falls_back_to_zip() {
        let with_exe = r#"{
            "tag_name": "v2.2.0",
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
        assert_eq!(info.asset_kind, Some(UpdateAssetKind::Executable));
        assert_eq!(
            info.asset_digest_sha256.as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );

        let zip_only = r#"{
            "tag_name": "v2.2.0",
            "html_url": "https://github.com/keylight-leo86/JMComic-Downloader-GUI/releases/tag/v2.2.0",
            "body": "ZIP 发布包",
            "assets": [
                {
                    "name": "JMComic-Downloader-GUI-2.2.0-Windows-x64.zip",
                    "browser_download_url": "https://example.com/app.zip",
                    "size": 5000000
                }
            ]
        }"#;
        let CheckOutcome::Available(info) = parse_release_check(zip_only, "2.1.0").unwrap() else {
            panic!("expected zip release");
        };
        assert_eq!(info.asset_kind, Some(UpdateAssetKind::ZipArchive));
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
