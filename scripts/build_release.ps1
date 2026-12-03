#Requires -Version 5.1
<#
.SYNOPSIS
    构建 Rust 版发布包：编译 release、运行测试与离线自检、整理 dist 目录、生成 ZIP 与 SHA256。

.DESCRIPTION
    产物（dist\）：
      JMComic-Downloader-GUI.exe
      使用说明.md / README.md / LICENSE / NOTICE / 迁移说明.md ...
      browser-extension\（仅包含运行所需文件，不含开发测试脚本）
      SHA256SUMS.txt
      JMComic-Downloader-GUI-<版本>-Windows-x64.zip
#>
$ErrorActionPreference = "Stop"
$repoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $repoRoot

$cargo = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
if (-not (Test-Path $cargo)) {
    $cargo = "cargo"
}

Write-Host "==> 运行测试"
& $cargo test --release --quiet
if ($LASTEXITCODE -ne 0) {
    throw "cargo test 失败（退出码 $LASTEXITCODE）"
}

Write-Host "==> 编译 release"
& $cargo build --release
if ($LASTEXITCODE -ne 0) {
    throw "cargo build 失败（退出码 $LASTEXITCODE）"
}

$exeSource = Join-Path $repoRoot "target\release\jmcomic-downloader-gui.exe"
if (-not (Test-Path $exeSource)) {
    throw "未找到构建产物：$exeSource"
}

$versionLine = (& $exeSource --version | Out-String).Trim()
$version = ($versionLine -split '\s+')[-1]
if (-not $version) {
    throw "无法解析版本号：$versionLine"
}
Write-Host "==> 版本：$version"

Write-Host "==> 离线自检"
& $exeSource --self-test | Out-Host
if ($LASTEXITCODE -ne 0) {
    throw "自检失败（退出码 $LASTEXITCODE）"
}

$dist = Join-Path $repoRoot "dist"
if (Test-Path $dist) {
    Remove-Item $dist -Recurse -Force
}
New-Item -ItemType Directory -Path $dist | Out-Null

$exeTarget = Join-Path $dist "JMComic-Downloader-GUI.exe"
Copy-Item $exeSource $exeTarget -Force

# 文档与许可证
$docFiles = @(
    @{ Source = Join-Path $repoRoot "docs\USER_GUIDE.md";          Target = "使用说明.md" },
    @{ Source = Join-Path $repoRoot "README.md";                   Target = "README.md" },
    @{ Source = Join-Path $repoRoot "docs\RUST_MIGRATION.md";      Target = "迁移说明.md" },
    @{ Source = Join-Path $repoRoot "docs\UPSTREAM.md";            Target = "UPSTREAM.md" },
    @{ Source = Join-Path $repoRoot "docs\DISCLAIMER.md";          Target = "DISCLAIMER.md" },
    @{ Source = Join-Path $repoRoot "docs\THIRD_PARTY_NOTICES.md"; Target = "THIRD_PARTY_NOTICES.md" },
    @{ Source = Join-Path $repoRoot "LICENSE";                     Target = "LICENSE" },
    @{ Source = Join-Path $repoRoot "NOTICE";                      Target = "NOTICE" },
    @{ Source = Join-Path $repoRoot "SECURITY.md";                 Target = "SECURITY.md" }
)
foreach ($doc in $docFiles) {
    if (Test-Path $doc.Source) {
        Copy-Item $doc.Source (Join-Path $dist $doc.Target) -Force
    }
}

# 浏览器扩展（仅打包运行时必要文件，排除单元测试与 package.json）
$extensionSource = Join-Path $repoRoot "browser-extension"
if (Test-Path $extensionSource) {
    $extensionTarget = Join-Path $dist "browser-extension"
    New-Item -ItemType Directory -Path $extensionTarget -Force | Out-Null
    $runtimeFiles = @(
        "manifest.json",
        "extractor.js",
        "popup.html",
        "popup.css",
        "popup.js",
        "README.md"
    )
    foreach ($file in $runtimeFiles) {
        $src = Join-Path $extensionSource $file
        if (Test-Path $src) {
            Copy-Item $src (Join-Path $extensionTarget $file) -Force
        }
    }
}

# 校验和
$hashLine = Get-FileHash -Algorithm SHA256 -Path $exeTarget
"$($hashLine.Hash.ToLower())  JMComic-Downloader-GUI.exe" |
    Set-Content -Path (Join-Path $dist "SHA256SUMS.txt") -Encoding utf8

# ZIP
$zipName = "JMComic-Downloader-GUI-$version-Windows-x64.zip"
$zipPath = Join-Path $dist $zipName
Compress-Archive -Path (Join-Path $dist "*") -DestinationPath $zipPath -Force
$zipHash = Get-FileHash -Algorithm SHA256 -Path $zipPath
Add-Content -Path (Join-Path $dist "SHA256SUMS.txt") -Value "$($zipHash.Hash.ToLower())  $zipName" -Encoding utf8

Write-Host ""
Write-Host "发布包已生成："
Get-ChildItem $dist | Select-Object Name, Length | Format-Table -AutoSize
Write-Host "校验和：$dist\SHA256SUMS.txt"
