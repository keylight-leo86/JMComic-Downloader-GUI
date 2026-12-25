<div align="center">

# JMComic Downloader GUI

**原生 Rust 打造的 Windows 桌面批量下载器 · 单个 EXE · 拿来即用**

把「找环境、跑脚本、解密拼图、合 PDF、删临时文件」这一整套麻烦事，浓缩成**复制车号 → 点击下载 → 打开 PDF** 三步。

[![CI](https://github.com/keylight-leo86/JMComic-Downloader-GUI/actions/workflows/ci.yml/badge.svg)](https://github.com/keylight-leo86/JMComic-Downloader-GUI/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/keylight-leo86/JMComic-Downloader-GUI?display_name=tag&color=16856b)](https://github.com/keylight-leo86/JMComic-Downloader-GUI/releases)
[![Rust](https://img.shields.io/badge/Rust-1.82%2B-orange?logo=rust)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/Platform-Windows%2010%2F11-0078D6?logo=windows)](https://github.com/keylight-leo86/JMComic-Downloader-GUI/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

[为什么做这个](#为什么做这个) · [核心亮点](#核心亮点) · [性能实测](#性能实测) · [快速上手](#快速上手) · [浏览器扩展](#浏览器扩展配合) · [命令行用法](#命令行模式) · [项目架构](#项目架构)

</div>

---

## 为什么做这个

最开始只是想在 Windows 上省心地把想看的本子存成干净的 PDF。用脚本当然也能搞定，但每次折腾 Python 环境、敲命令、看满屏图片散落一地、合完 PDF 还得手动清缓存，总觉得少了点“顺手”。

于是先有了 Tkinter 图形界面版；后来为了摆脱 Python 运行时、彻底拉满下载与图片处理速度，干脆在 **v2.0** 用 **Rust** 从头重写了一遍：

- **零依赖，一个文件就能跑**：双击 EXE 直接启动，不用装 Python，不用配环境变量，拷到 U 盘都能随身带。
- **快且克制**：三级异步并发 + 原生图片管线，能直写就不解码，能无损嵌 PDF 就不二次压画质。
- **收尾很体面**：PDF 页数校验通过才清理中间图片；中途想停，也不会粗暴杀进程，而是等手头在传的图落盘后优雅停下，下次还能直接续传。

> **关于上游与衍生关系**：本项目受开源项目 [`hect0x7/JMComic-Crawler-Python`](https://github.com/hect0x7/JMComic-Crawler-Python) 启发，沿用其核心协议与业务规则，现已完全重写为原生 Rust 实现（仓库中不再保留 Python 代码）。本项目并非 JMComic、18comic 或上游作者的官方发行版，完整衍生声明与版权保留见 [docs/UPSTREAM.md](docs/UPSTREAM.md)。

---

## 核心亮点

### 开箱即用的桌面体验
- **Windows 11 原生感**：后台静默监听系统浅色/深色模式与系统强调色变化，标题栏提供三段式胶囊切换器（`自动 / 浅色 / 深色`）。
- **照顾不同屏幕的字号缩放**：支持 `100% / 110% / 125% / 150%` 下拉选择，也可以用 `Ctrl + =` / `Ctrl + -`（5% 步进，80%–200%）和 `Ctrl + 0` 随时调整。
- **顺手的批量输入与拖拽导入**：车号、带 `JM` 前缀的编号、详情页或章节链接混着粘贴都行；内置一键「粘贴」，输入时实时显示已识别数量与去重统计，「整理」支持从杂乱文本中直接提取车号，也支持将保存目录、`.txt` 清单或 `.yml/.yaml` 配置直接拖入窗口。
- **主次分明的布局与并发预设**：左侧高频任务一目了然，低频网络/高级配置可折叠并在标题栏实时展示参数摘要，自动记忆窗口尺寸与卡片折叠状态；内置「稳健 / 均衡 / 极速」三档并发预设。
- **总览指标、分级彩色日志与一键补下**：右侧顶部展示本子/章节/图片/PDF 实时计数、进度条与滑动窗口网速；结构化分级日志支持关键词实时搜索、「仅看异常」、自动滚底开关与一键复制；遇到部分失败时，可直接一键回填失败车号重试。
- **防超时检查更新与无黑框自替换**：启动时通过网页 `302` 零配额预检新版本（无网或已是最新时不打扰、不占 API 配额），未开启系统全局代理时自动回退尝试本机已登记代理端口；确认后后台流式下载（支持随时取消或跳过版本）并强制校验 SHA-256，安全替换并自动重启。

### 认真打磨的下载与 PDF 管线
- **三级并发限流**：本子 / 章节 / 图片分别独立控制并发（默认 `4 / 8 / 32`，最高可调至 `32 / 64 / 128`），无 GIL 和线程栈负担。
- **能直写绝不重编码**：不需要解密且保持原格式的图片，通过 `.part` 原子落盘直接写入原始字节；需要解密时只解码、编码各一次。
- **流式低内存无损 PDF**：逐页流式解码与缓冲写入（长篇 WebP 本子峰值内存 `< 20 MB`），JPEG 以 `DCTDecode` 原样直嵌 PDF，其他格式以 `FlateDecode` 无损写入，同名不同车号自动消歧为 `本子名 [JM车号].pdf`。
- **安全清理 & 失败隔离**：PDF 生成后先校验页数，校验通过才删除该章节的临时图片；单图或单章失败不会拖垮整批任务，失败章节的图片会完整保留方便排查重试。

<!--
📸 界面预览提示：
后续可以把浅色 / 深色界面截图放入 docs/assets/（记得在 .gitignore 中放行该目录），取消下方注释即可在 GitHub 首页展示：

<p align="center">
  <img src="docs/assets/preview-light.png" width="48%" alt="浅色模式预览" />
  <img src="docs/assets/preview-dark.png" width="48%" alt="深色模式预览" />
</p>
-->

---

## 性能实测

同一台机器、同一批图片（1200×1700 JPEG，取 30 次平均，Rust 启用 `mimalloc` 分配器）：

| 处理场景 | 旧版 Python (Pillow) | 现版 Rust | 速度提升 |
| --- | :---: | :---: | :---: |
| 保存单张图（无需解密、保持原格式） | 16.4 ms | **0.67 ms** | **≈ 24×** |
| 竖切解密 + WebP 无损重编码 | 2103 ms | **23.5 ms** | **≈ 89×** |
| 20 页 JPEG 合并 PDF（直嵌不重编码） | 30.1 ms | **23.2 ms** | **≈ 1.3×** |

除了单图管线，整体链路也针对高吞吐做了细化：
- **请求路径减负**：预构建请求头、`Arc` 共享域名列表、按图片序号自动分摊流量到多个 CDN。
- **CPU / I/O 隔离**：解码、竖切、编码与 PDF 生成运行在 `spawn_blocking`，并独立限制 PDF 并发（默认 2），避免同时读写引发磁盘抖动。
- **UI 永不卡顿**：日志以 100 ms 批次合并刷新，高频并发下界面依然跟手。

> 想亲自验证？运行 `cargo run --release --example pipeline_bench` 即可复现 Rust 侧基准数据（旧版 Python 数据来自已归档的 v1.2.0 实现）。

---

## 快速上手

### 方式一：直接下载成品（推荐大多数用户）

1. 前往 [**Releases**](https://github.com/keylight-leo86/JMComic-Downloader-GUI/releases) 页面，下载最新的 `JMComic-Downloader-GUI-<版本>-Windows-x64.zip`。
2. **完整解压**到任意目录（不要在压缩包内直接双击运行）。
3. 双击 `JMComic-Downloader-GUI.exe` 即可使用。
4. 粘贴车号或链接 → 确认保存位置 → 点击 **开始下载**（或按 `Ctrl + Enter`）→ 完成后点击 **打开 PDF 目录**。

支持的输入格式示例：

```text
1455254
JM1455254
https://devapp.18comic.cc/comic/detail?id=1455254
```

> 默认保存到 EXE 同级目录下的 `下载` 文件夹，最终 PDF 位于其中的 `PDF` 子目录；如果你想固定存放位置，手动选择一次自定义目录后就会自动记住。详细排错与说明请见 [docs/USER_GUIDE.md](docs/USER_GUIDE.md)。

### 方式二：从源码编译（开发者）

环境要求：**Windows 10/11**、**Rust 1.82+**（MSVC 工具链）。

```powershell
# 克隆仓库
git clone https://github.com/keylight-leo86/JMComic-Downloader-GUI.git
cd JMComic-Downloader-GUI

# 直接编译运行
cargo build --release
.\target\release\jmcomic-downloader-gui.exe
```

仓库也准备了两个开箱即用的 PowerShell 构建脚本（位于 `scripts/`）：

```powershell
# 一键编译并复制 EXE 到根目录（双击 JMComic-Downloader-GUI.exe 即可无黑框启动）
.\scripts\build_exe.ps1

# 跑测试 + 离线自检 + 打包完整发布 ZIP 与 SHA256SUMS.txt（输出到 dist\）
.\scripts\build_release.ps1
```

---

## 浏览器扩展配合

仓库内置了一个轻量的 Chromium（Edge / Chrome）扩展 `browser-extension/`，专门用来解决“开了一堆标签页懒得一个个复制链接”的痛点：

1. 打开 `edge://extensions/` 或 `chrome://extensions/`，开启**开发者模式**。
2. 点击**加载已解压的扩展程序**，选择解压后的 `browser-extension` 文件夹（加载后请勿移动该文件夹）。
3. 在同一个浏览器窗口打开想下载的页面，点一下扩展图标 → **复制车号**或**复制链接** → 回到桌面端 `Ctrl + V` 直接开下。

更多细节与排障见 [browser-extension/README.md](browser-extension/README.md)。

---

## 命令行模式

同一个 EXE 也内置了完整的无界面 CLI，适合写批处理脚本或自动化任务：

```powershell
# 下载整本到指定目录
.\jmcomic-downloader-gui.exe --cli --kind album --id 1455254 --output D:\Comics

# 批量下载章节并自定义并发
.\jmcomic-downloader-gui.exe --cli --kind photo --id 1455254 --id JM1455255 `
    --image-threads 16 --photo-threads 4 --album-threads 2

# 指定代理与自定义接口 / CDN 域名
.\jmcomic-downloader-gui.exe --cli --kind album --id 1455254 `
    --proxy 127.0.0.1:7890 --api-domain www.cdngwc.cc --image-domain cdn-msp2.jmapiproxy2.cc

# 离线自检（不联网，验证加解密、图片还原、PDF 生成与页数校验）
.\jmcomic-downloader-gui.exe --self-test
```

<details>
<summary>展开查看完整 CLI 参数与退出码说明</summary>

```text
--cli                      不启动图形界面，直接执行下载
--self-test                离线自检（加密、图片解密、PDF 生成与校验，不联网）
--kind <album|photo>       本子 / 章节
--id <ID>                  车号或链接，可重复；单个参数内也可分隔多个
--output <DIR>             保存位置
--client <api|html>        移动端 API（默认）/ 网页端 HTML
--image-format <original|jpg|png|webp>
--image-threads <N>        图片并发（1-128）
--photo-threads <N>        章节并发（1-64）
--album-threads <N>        本子并发（1-32，批量车号）
--proxy <system|none|host:port>
--option <FILE>            高级 YAML 配置
--log-file <FILE>          额外写入日志文件
--api-domain <DOMAIN>      自定义接口域名（可重复，支持 host / host:port / 完整 URL）
--image-domain <DOMAIN>    自定义图片 CDN 域名（可重复）
```

**退出码**：`0` 全部成功 · `2` 存在部分失败项（详见日志） · `1` 致命错误 · `64` 参数错误。

</details>

<details>
<summary>展开查看高级 YAML 配置示例与早期 Python 版差异</summary>

支持兼容上游配置中与下载相关的子集（`plugins` 等未支持项会打印提示后忽略，不会静默失效）：

```yaml
dir_rule:
  base_dir: D:/Comics
download:
  cache: true
  image:
    decode: true
    suffix: .webp
  threading:
    image: 64
    photo: 12
client:
  impl: api
  retry_times: 3
  postman:
    meta_data:
      proxies: 127.0.0.1:7890
```

**与早期 Python 版（v1.2.0）的主要差异：**

| 项目 | 说明 |
| --- | --- |
| 运行时与源码 | Python 代码已全部移除，仓库仅保留 Rust 实现 |
| 插件（`plugins`） | 未迁移；YAML 中的 `plugins` 会给出提示后忽略 |
| 繁简转换（`zhconv`） | 未迁移，目录与文件名保留原始标题 |
| 搜索 / 收藏 / 登录 / 评论 | 未迁移，专注于「下载 → PDF」核心链路 |
| 设置文件 | 与旧版完全兼容：`%LOCALAPPDATA%\JMComic-Downloader-GUI\settings.json` |
| 停止机制 | 协作式取消，不再粗暴 `taskkill` 杀进程树 |
| PDF 引擎 | 自研写入：JPEG `DCTDecode` 直嵌，其余 `FlateDecode` 无损嵌入，96 DPI 与 `img2pdf` 一致 |

详细迁移笔记与踩坑记录见 [docs/RUST_MIGRATION.md](docs/RUST_MIGRATION.md)。

</details>

---

## 项目架构

下载流水线一览：

```text
车号/链接 ─▶ 本子详情 ─┬─▶ 章节详情 ─┬─▶ 图片并发下载 ─▶ 解密/转码 ─▶ 落盘
                       │             ├─▶ …（章节并发）
                       │             └─▶ 全部成功 ─▶ 生成 PDF ─▶ 校验页数 ─▶ 清理中间图与空目录
                       └─▶ …（本子并发）
```

<details>
<summary>展开查看目录与模块说明</summary>

```text
JMComic-Downloader-GUI/
├─ src/
│  ├─ main.rs         CLI 参数解析、无界面执行、GUI 入口
│  ├─ lib.rs          核心库模块树
│  ├─ gui/            egui Windows 11 风格图形界面（mod / theme / widgets / log_view）
│  ├─ win_theme.rs    Windows 浅色/深色模式与系统强调色读取
│  ├─ download.rs     三级并发编排、进度统计、安全清理
│  ├─ api.rs          移动端 API 客户端、域名轮换、重试与图片抓取
│  ├─ html_client.rs  网页端 HTML 正则解析
│  ├─ http.rs         HTTP 客户端（连接池 / Cookie / 系统代理）
│  ├─ crypto.rs       token 签名计算、AES-256-ECB 响应解密
│  ├─ imageio.rs      竖切解密、格式转换、免解码快速直写
│  ├─ pdf.rs          自研 PDF 生成器与页数校验
│  ├─ naming.rs       车号解析、Windows 文件名清洗、PDF 命名规则
│  ├─ option.rs       YAML 配置子集解析
│  ├─ settings.rs     用户设置持久化与旧版迁移
│  ├─ updater.rs      GitHub Release 检查、SHA-256 校验与无黑框自替换更新
│  ├─ events.rs       日志管道、协作式停止标记、原子进度统计
│  ├─ error.rs        统一错误类型与简明错误文案
│  ├─ config.rs       全局常量、默认域名、密钥与并发上限
│  ├─ types.rs        Album / Episode / Photo 领域模型
│  └─ selftest.rs     不联网离线自检
├─ tests/             基于本地模拟 API 的端到端测试（真实 AES + 真实 JPEG）
├─ examples/          图片管线基准与 PDF 回环校验工具
├─ browser-extension/ Edge / Chrome 标签页批量收集扩展
├─ scripts/           本地构建与发布打包脚本（build_exe / build_release）
└─ docs/              用户手册、迁移记录、上游与法律声明、截图素材（assets/）
```

</details>

### 运行测试

```powershell
# Rust 单元测试 + 模拟 API 端到端测试
cargo test

# 离线冒烟自检
cargo run --release -- --self-test

# 浏览器扩展测试
cd browser-extension && npm test
```

---

## 隐私、使用边界与致谢

- **安全与隐私**：提交 Issue 时，请勿附带账号、密码、Cookie、Token、个人完整路径或受限内容截图；程序设置仅保存在本地 `%LOCALAPPDATA%\JMComic-Downloader-GUI\settings.json`。
- **使用边界**：本仓库不托管、不提供任何漫画或媒体内容。请仅用于下载你有权访问和保存的内容，并自觉遵守当地法律法规、站点条款与版权要求。更多说明见 [SECURITY.md](SECURITY.md) 与 [docs/DISCLAIMER.md](docs/DISCLAIMER.md)。
- **致谢**：由衷感谢 [`hect0x7`](https://github.com/hect0x7) 开源的 `JMComic-Crawler-Python`，没有上游扎实清晰的协议与算法沉淀，就没有这个原生重写版本；也感谢所有提供建议、反馈和 Star 的朋友。
- **参与贡献**：发现 Bug 或有顺手的小点子，欢迎来提 Issue / PR，提交前请先看一下 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 许可证

本项目完整保留上游 MIT License 与原始版权声明：

```text
Copyright (c) 2023 hect0x7
```

详见 [LICENSE](LICENSE)，第三方 Rust crate 许可清单见 [docs/THIRD_PARTY_NOTICES.md](docs/THIRD_PARTY_NOTICES.md)。
