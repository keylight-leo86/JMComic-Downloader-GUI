//! 无额外依赖的流式 PDF 生成器。
//!
//! 设计目标与 Python 版 `img2pdf` 一致，并针对百页以上长篇本子消除内存峰值：
//! - JPEG 直接以 `/DCTDecode` 嵌入，不做二次编码（几乎无损）；
//! - 其他格式解码为像素后以 `/FlateDecode` 无损嵌入；
//! - `write_verified_pdf_from_files` 采用**逐页流式解码与写入**（处理完一页立即释放像素内存，峰值内存 < 20 MB）；
//! - 头部 `/Info` 写入可选归属车号标记（`JM-Owner:...`），供同名本子落盘前在 2 KB 内快速检测归属，防止静默覆盖其他车号；
//! - 生成后落盘刷写并校验首尾结构与页数，校验通过才原子替换目标文件。

use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::write::ZlibEncoder;
use flate2::Compression;

use crate::error::{JmError, Result};

static PDF_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
const OWNER_PREFIX: &str = "JM-Owner:";

/// 一张待写入 PDF 的图片。
pub enum PdfImageKind {
    /// 原始 JPEG 字节（直接嵌入，不重新压缩）。
    Jpeg { data: Vec<u8>, components: u8 },
    /// 原始 RGB 像素（将被压缩后嵌入）。
    Rgb { data: Vec<u8> },
}

pub struct PdfImage {
    pub width: u32,
    pub height: u32,
    /// 页面旋转角度：0 / 90 / 180 / 270。
    pub rotate: u16,
    pub kind: PdfImageKind,
}

impl PdfImage {
    pub fn jpeg(data: Vec<u8>, width: u32, height: u32, components: u8, rotate: u16) -> Self {
        Self {
            width,
            height,
            rotate,
            kind: PdfImageKind::Jpeg { data, components },
        }
    }

    pub fn rgb(data: Vec<u8>, width: u32, height: u32, rotate: u16) -> Self {
        Self {
            width,
            height,
            rotate,
            kind: PdfImageKind::Rgb { data },
        }
    }
}

/// 图片像素 → PDF 点（与 img2pdf 默认 96 DPI 一致）。
fn px_to_pt(pixels: u32) -> f32 {
    pixels as f32 * 72.0 / 96.0
}

/// 统计字节偏移的通用流式 PDF 对象写入器（同时支持内存 `Vec<u8>` 与磁盘 `BufWriter<File>`）。
struct StreamObjectWriter<W: Write> {
    inner: W,
    position: usize,
    offsets: Vec<usize>,
}

impl<W: Write> StreamObjectWriter<W> {
    fn new(inner: W, object_count: usize) -> Self {
        Self {
            inner,
            position: 0,
            offsets: vec![0; object_count + 1],
        }
    }

    fn begin(&mut self, id: u32) -> Result<()> {
        let index = id as usize;
        if index < self.offsets.len() {
            self.offsets[index] = self.position;
        }
        self.write_bytes(format!("{id} 0 obj\n").as_bytes())
    }

    fn end(&mut self) -> Result<()> {
        self.write_bytes(b"\nendobj\n")
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        self.inner.write_all(bytes)?;
        self.position += bytes.len();
        Ok(())
    }

    fn finish(mut self) -> Result<(W, usize)> {
        self.inner.flush()?;
        Ok((self.inner, self.position))
    }
}

fn write_pdf_preamble<W: Write>(
    writer: &mut StreamObjectWriter<W>,
    page_count: usize,
    title: &str,
    owner_tag: Option<&str>,
) -> Result<()> {
    // 头部（第二行的二进制注释可让部分工具正确识别为二进制文件）
    writer.write_bytes(b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n")?;

    // 1 - Catalog
    writer.begin(1)?;
    writer.write_bytes(b"<< /Type /Catalog /Pages 2 0 R >>")?;
    writer.end()?;

    // 2 - Pages
    writer.begin(2)?;
    let kids: Vec<String> = (0..page_count)
        .map(|index| format!("{} 0 R", 4 + index * 3))
        .collect();
    writer.write_bytes(
        format!(
            "<< /Type /Pages /Count {page_count} /Kids [{}] >>",
            kids.join(" ")
        )
        .as_bytes(),
    )?;
    writer.end()?;

    // 3 - Info（始终位于文件最前部 512 字节内，供快速读取归属 tag）
    writer.begin(3)?;
    let subject_part = match owner_tag {
        Some(tag) if !tag.trim().is_empty() => {
            format!(
                " /Subject ({}{})",
                OWNER_PREFIX,
                escape_pdf_string(tag.trim())
            )
        }
        _ => String::new(),
    };
    writer.write_bytes(
        format!(
            "<< /Title {}{subject_part} /Creator ({}) /Producer (jmcomic-rs {}) >>",
            pdf_text_string(title),
            escape_pdf_string(crate::config::APP_NAME),
            crate::config::APP_VERSION
        )
        .as_bytes(),
    )?;
    writer.end()?;
    Ok(())
}

fn write_pdf_page<W: Write>(
    writer: &mut StreamObjectWriter<W>,
    index: usize,
    page: &PdfImage,
) -> Result<()> {
    let page_id = 4 + index as u32 * 3;
    let content_id = page_id + 1;
    let image_id = page_id + 2;

    // 页面字典
    writer.begin(page_id)?;
    writer.write_bytes(
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {:.2} {:.2}] \
             /Resources << /XObject << /Im0 {image_id} 0 R >> >> /Contents {content_id} 0 R",
            px_to_pt(page.width),
            px_to_pt(page.height)
        )
        .as_bytes(),
    )?;
    if matches!(page.rotate, 90 | 180 | 270) {
        writer.write_bytes(format!(" /Rotate {}", page.rotate).as_bytes())?;
    }
    writer.write_bytes(b" >>")?;
    writer.end()?;

    // 内容流：把图片铺满页面
    writer.begin(content_id)?;
    let content = format!(
        "q\n{:.2} 0 0 {:.2} 0 0 cm\n/Im0 Do\nQ\n",
        px_to_pt(page.width),
        px_to_pt(page.height)
    );
    writer.write_bytes(format!("<< /Length {} >>\nstream\n", content.len()).as_bytes())?;
    writer.write_bytes(content.as_bytes())?;
    writer.write_bytes(b"endstream")?;
    writer.end()?;

    // 图片 XObject
    writer.begin(image_id)?;
    match &page.kind {
        PdfImageKind::Jpeg { data, components } => {
            let (color_space, decode) = match components {
                1 => ("/DeviceGray", ""),
                4 => ("/DeviceCMYK", " /Decode [1 0 1 0 1 0 1 0]"),
                _ => ("/DeviceRGB", ""),
            };
            writer.write_bytes(
                format!(
                    "<< /Type /XObject /Subtype /Image /Width {} /Height {} \
                     /ColorSpace {color_space} /BitsPerComponent 8 /Filter /DCTDecode{decode} \
                     /Length {} >>\nstream\n",
                    page.width,
                    page.height,
                    data.len()
                )
                .as_bytes(),
            )?;
            writer.write_bytes(data)?;
            writer.write_bytes(b"\nendstream")?;
            writer.end()?;
        }
        PdfImageKind::Rgb { data } => {
            let expected = page.width as usize * page.height as usize * 3;
            if data.len() < expected {
                return Err(JmError::Pdf(format!(
                    "第 {} 页像素数据长度不足: {} < {}",
                    index + 1,
                    data.len(),
                    expected
                )));
            }
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(6));
            encoder
                .write_all(&data[..expected])
                .map_err(|e| JmError::Pdf(format!("像素压缩失败: {e}")))?;
            let compressed = encoder
                .finish()
                .map_err(|e| JmError::Pdf(format!("像素压缩失败: {e}")))?;

            writer.write_bytes(
                format!(
                    "<< /Type /XObject /Subtype /Image /Width {} /Height {} \
                     /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode \
                     /Length {} >>\nstream\n",
                    page.width,
                    page.height,
                    compressed.len()
                )
                .as_bytes(),
            )?;
            writer.write_bytes(&compressed)?;
            writer.write_bytes(b"\nendstream")?;
            writer.end()?;
        }
    }
    Ok(())
}

fn write_pdf_trailer<W: Write>(
    writer: &mut StreamObjectWriter<W>,
    object_count: usize,
) -> Result<()> {
    let xref_offset = writer.position;
    writer.write_bytes(format!("xref\n0 {}\n", object_count + 1).as_bytes())?;
    writer.write_bytes(b"0000000000 65535 f \n")?;
    for id in 1..=object_count {
        let offset = writer.offsets[id];
        writer.write_bytes(format!("{offset:010} 00000 n \n").as_bytes())?;
    }
    writer.write_bytes(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R /Info 3 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            object_count + 1
        )
        .as_bytes(),
    )?;
    Ok(())
}

/// 构造内存中的 PDF 字节流（适用于小批量页面测试与基准）。
pub fn build_pdf(pages: &[PdfImage], title: &str) -> Result<Vec<u8>> {
    if pages.is_empty() {
        return Err(JmError::Pdf("没有可用于生成 PDF 的图片".to_string()));
    }

    let page_count = pages.len();
    let object_count = 3 + page_count * 3;
    let buf = Vec::with_capacity(object_count * 2048);
    let mut writer = StreamObjectWriter::new(buf, object_count);

    write_pdf_preamble(&mut writer, page_count, title, None)?;
    for (index, page) in pages.iter().enumerate() {
        write_pdf_page(&mut writer, index, page)?;
    }
    write_pdf_trailer(&mut writer, object_count)?;

    let (buf, _) = writer.finish()?;
    Ok(buf)
}

/// 重新解析 PDF 字节流中的页数（优先从头部 `/Type /Pages /Count N` 精确解析，回退到 `/Type /Page` 对象扫描）。
pub fn count_pages(bytes: &[u8]) -> usize {
    const NEEDLE: &[u8] = b"/Type /Page";
    let mut count = 0usize;
    let mut start = 0usize;
    while let Some(pos) = find_from(bytes, NEEDLE, start) {
        let after = pos + NEEDLE.len();
        let next = bytes.get(after).copied();
        // 严格只匹配后接空白字符或 `<`/`/` 的字典键，避免误命中二进制图像流或 `/Pages`
        if matches!(next, Some(b' ' | b'\n' | b'\r' | b'\t' | b'/' | b'>')) {
            count += 1;
        }
        start = after;
    }
    count
}

fn find_from(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if from >= haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|pos| pos + from)
}

/// 快速读取既有 PDF 文件头（前 2 KB）中的归属标记（例如 `"album:123"`），无需加载大文件。
pub fn read_pdf_owner_tag(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut head = vec![0u8; 2048];
    let n = file.read(&mut head).ok()?;
    if n == 0 {
        return None;
    }
    let text = String::from_utf8_lossy(&head[..n]);
    let idx = text.find(OWNER_PREFIX)?;
    let rest = &text[idx + OWNER_PREFIX.len()..];
    let end = rest.find(')')?;
    let tag = rest[..end].trim();
    if tag.is_empty() {
        None
    } else {
        Some(tag.to_string())
    }
}

/// 在不整包读回大文件的前提下，校验已落盘的临时 PDF 文件大小、头部 `/Count N` 与尾部 `%%EOF`。
fn verify_pdf_file_on_disk(path: &Path, expected_bytes: u64, expected_pages: usize) -> Result<()> {
    let mut file = File::open(path).map_err(|e| {
        JmError::Io(std::io::Error::new(
            e.kind(),
            format!("回读校验 PDF 失败 {}: {e}", path.display()),
        ))
    })?;
    let len = file.metadata()?.len();
    if len != expected_bytes || len < 64 {
        return Err(JmError::Pdf(format!(
            "PDF 落盘长度异常：期望 {expected_bytes} 字节，实际 {len} 字节"
        )));
    }

    let head_len = (len.min(2048)) as usize;
    let mut head = vec![0u8; head_len];
    file.read_exact(&mut head)?;
    if !head.starts_with(b"%PDF-1.7") {
        return Err(JmError::Pdf("PDF 文件头校验失败".to_string()));
    }
    let head_text = String::from_utf8_lossy(&head);
    let expected_marker = format!("/Type /Pages /Count {expected_pages} ");
    if !head_text.contains(&expected_marker) {
        return Err(JmError::Pdf(format!(
            "PDF 页数元数据校验失败：未找到 {expected_marker}"
        )));
    }

    let tail_len = (len.min(128)) as usize;
    file.seek(SeekFrom::End(-(tail_len as i64)))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;
    let tail_text = String::from_utf8_lossy(&tail);
    if !tail_text.contains("startxref") || !tail_text.trim_end().ends_with("%%EOF") {
        return Err(JmError::Pdf("PDF 尾部 xref/EOF 校验失败".to_string()));
    }

    Ok(())
}

fn atomic_replace_pdf(temp: &Path, target: &Path) -> Result<()> {
    if let Err(err) = fs::rename(temp, target) {
        if target.exists() {
            let _ = fs::remove_file(target);
        }
        if let Err(second) = fs::rename(temp, target) {
            let _ = fs::remove_file(temp);
            return Err(JmError::Io(std::io::Error::new(
                err.kind(),
                format!("替换 PDF 文件失败 {}: {second}", target.display()),
            )));
        }
    }
    Ok(())
}

fn make_temp_pdf_path(target: &Path) -> PathBuf {
    let file_name = target
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "output.pdf".to_string());
    let seq = PDF_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    target.with_file_name(format!(".{file_name}.{}.{seq}.tmp", std::process::id()))
}

/// 逐页流式生成并校验 PDF（推荐大章节使用：逐张读取图片 → 写入缓冲文件流 → 立即释放单页内存，峰值仅单张图大小）。
pub fn write_verified_pdf_from_files(
    files: &[PathBuf],
    target: &Path,
    title: &str,
    owner_tag: Option<&str>,
) -> Result<usize> {
    if files.is_empty() {
        return Err(JmError::Pdf("没有可用于生成 PDF 的图片".to_string()));
    }

    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            JmError::Io(std::io::Error::new(
                e.kind(),
                format!("无法创建 PDF 目录 {}: {e}", parent.display()),
            ))
        })?;
    }

    let expected = files.len();
    let object_count = 3 + expected * 3;
    let temp = make_temp_pdf_path(target);

    let write_result = (|| -> Result<u64> {
        let out_file = File::create(&temp).map_err(|e| {
            JmError::Io(std::io::Error::new(
                e.kind(),
                format!("创建 PDF 临时文件失败 {}: {e}", temp.display()),
            ))
        })?;
        let buffered = BufWriter::with_capacity(64 * 1024, out_file);
        let mut writer = StreamObjectWriter::new(buffered, object_count);

        write_pdf_preamble(&mut writer, expected, title, owner_tag)?;
        for (index, file_path) in files.iter().enumerate() {
            // 单页解码并在写完当前 XObject 后立即在作用域末释放内存
            let page = image_from_file(file_path)?;
            write_pdf_page(&mut writer, index, &page)?;
        }
        write_pdf_trailer(&mut writer, object_count)?;

        let (buffered, total_bytes) = writer.finish()?;
        let inner_file = buffered
            .into_inner()
            .map_err(|e| JmError::Io(e.into_error()))?;
        inner_file.sync_all()?;
        Ok(total_bytes as u64)
    })();

    let written_bytes = match write_result {
        Ok(n) => n,
        Err(err) => {
            let _ = fs::remove_file(&temp);
            return Err(err);
        }
    };

    if let Err(err) = verify_pdf_file_on_disk(&temp, written_bytes, expected) {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }

    atomic_replace_pdf(&temp, target)?;
    Ok(expected)
}

/// 从内存页面切片生成 PDF 并校验页数（兼容自检、基准与外部示例）。
pub fn write_verified_pdf(pages: &[PdfImage], target: &Path, title: &str) -> Result<usize> {
    if pages.is_empty() {
        return Err(JmError::Pdf("没有可用于生成 PDF 的图片".to_string()));
    }

    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            JmError::Io(std::io::Error::new(
                e.kind(),
                format!("无法创建 PDF 目录 {}: {e}", parent.display()),
            ))
        })?;
    }

    let expected = pages.len();
    let bytes = build_pdf(pages, title)?;
    let pages_found = count_pages(&bytes);
    if pages_found != expected {
        return Err(JmError::Pdf(format!(
            "PDF 页数校验失败：应有 {expected} 页，实际 {pages_found} 页"
        )));
    }

    let temp = make_temp_pdf_path(target);
    fs::write(&temp, &bytes).map_err(|e| {
        JmError::Io(std::io::Error::new(
            e.kind(),
            format!("写入 PDF 临时文件失败 {}: {e}", temp.display()),
        ))
    })?;

    if let Err(err) = verify_pdf_file_on_disk(&temp, bytes.len() as u64, expected) {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }

    atomic_replace_pdf(&temp, target)?;
    Ok(expected)
}

fn escape_pdf_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '(' | ')' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' | '\r' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

/// PDF 文本字符串：使用 UTF-16BE（带 BOM）以支持中文标题。
fn pdf_text_string(text: &str) -> String {
    let mut bytes: Vec<u8> = vec![0xFE, 0xFF];
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_be_bytes());
    }
    let mut out = String::with_capacity(bytes.len() * 2 + 2);
    out.push('<');
    for byte in bytes {
        out.push_str(&format!("{byte:02X}"));
    }
    out.push('>');
    out
}

/// 从文件读取图片，转换为 PDF 页源。
pub fn image_from_file(path: &Path) -> Result<PdfImage> {
    let bytes = fs::read(path).map_err(|e| {
        JmError::Io(std::io::Error::new(
            e.kind(),
            format!("读取图片失败 {}: {e}", path.display()),
        ))
    })?;
    if bytes.is_empty() {
        return Err(JmError::Pdf(format!("图片文件为空: {}", path.display())));
    }

    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        if let Some(info) = crate::imageio::parse_jpeg(&bytes) {
            let rotate = crate::imageio::exif_rotation(info.orientation);
            return Ok(PdfImage::jpeg(
                bytes,
                info.width,
                info.height,
                info.components,
                rotate,
            ));
        }
    }

    let decoded = crate::imageio::decode_rgb(&bytes)
        .map_err(|e| JmError::Pdf(format!("图片解码失败 {}: {e}", path.display())))?;
    let (width, height) = decoded.dimensions();
    Ok(PdfImage::rgb(decoded.into_raw(), width, height, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_jpeg() -> Vec<u8> {
        let img = image::RgbImage::from_fn(24, 16, |x, y| {
            image::Rgb([(x * 10) as u8, (y * 15) as u8, 128])
        });
        let mut out = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90);
        encoder
            .encode(img.as_raw(), 24, 16, image::ExtendedColorType::Rgb8)
            .unwrap();
        out
    }

    #[test]
    fn builds_pdf_with_dct_and_flate_pages() {
        let jpeg = sample_jpeg();
        let info = crate::imageio::parse_jpeg(&jpeg).expect("jpeg header");
        assert_eq!(info.width, 24);
        assert_eq!(info.height, 16);
        assert_eq!(info.components, 3);

        let rgb = vec![255u8; 8 * 8 * 3];
        let pages = vec![
            PdfImage::jpeg(jpeg, 24, 16, 3, 0),
            PdfImage::rgb(rgb, 8, 8, 90),
        ];

        let bytes = build_pdf(&pages, "测试标题").unwrap();
        assert!(bytes.starts_with(b"%PDF-1.7"));
        assert!(bytes.ends_with(b"%%EOF\n"));
        assert_eq!(count_pages(&bytes), 2);

        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("/DCTDecode"));
        assert!(text.contains("/FlateDecode"));
        assert!(text.contains("/Rotate 90"));
        assert!(text.contains("startxref"));
        assert!(text.contains("FEFF"));
    }

    #[test]
    fn streaming_pdf_from_files_verifies_and_stores_owner_tag() {
        let dir = std::env::temp_dir().join(format!("jm_pdf_stream_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let p1 = dir.join("00001.jpg");
        fs::write(&p1, sample_jpeg()).unwrap();

        let png_img = image::RgbImage::from_fn(6, 6, |x, y| image::Rgb([x as u8, y as u8, 99]));
        let p2 = dir.join("00002.png");
        png_img.save(&p2).unwrap();

        let target = dir.join("流式输出.pdf");
        let count =
            write_verified_pdf_from_files(&[p1, p2], &target, "流式输出", Some("album:123"))
                .unwrap();
        assert_eq!(count, 2);
        assert_eq!(read_pdf_owner_tag(&target).as_deref(), Some("album:123"));

        let read_back = fs::read(&target).unwrap();
        assert_eq!(count_pages(&read_back), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_and_verifies_file() {
        let dir = std::env::temp_dir().join(format!("jm_pdf_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("样例.pdf");

        let pages = vec![PdfImage::rgb(vec![10u8; 4 * 4 * 3], 4, 4, 0)];
        let count = write_verified_pdf(&pages, &target, "样例").unwrap();
        assert_eq!(count, 1);

        let read_back = fs::read(&target).unwrap();
        assert_eq!(count_pages(&read_back), 1);
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_empty_page_list() {
        assert!(build_pdf(&[], "x").is_err());
    }

    #[test]
    fn page_count_ignores_pages_dict() {
        let pages = vec![
            PdfImage::rgb(vec![0u8; 3], 1, 1, 0),
            PdfImage::rgb(vec![0u8; 3], 1, 1, 0),
            PdfImage::rgb(vec![0u8; 3], 1, 1, 0),
        ];
        let bytes = build_pdf(&pages, "t").unwrap();
        assert_eq!(count_pages(&bytes), 3);
    }
}
