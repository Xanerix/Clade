# 构建 AI Studio sidecar：把 AIStudio2API 的 CLI 版编成 clade 自带的 aistudio2api.exe。
#
# 依赖（首次运行会下载到 %LOCALAPPDATA%\clade\build\aistudio）：
#   - llvm-mingw ucrt-x86_64（提供 x86_64-w64-mingw32-clang/clang++）
#   - Mag1cFall/firefox 的补丁版 SpiderMonkey v159.0-aistudio2api.3 静态库
#   - Mag1cFall/libwebp 的静态库
#
# 源码目录默认取环境变量 AISTUDIO2API_PATH，否则用同级目录 ..\AIStudio2API。
# 产物写入 src-tauri\resources\aistudio2api.exe，不提交到仓库。

param(
    [string]$Source = $(if ($env:AISTUDIO2API_PATH) { $env:AISTUDIO2API_PATH } else { Join-Path $PSScriptRoot "..\..\AIStudio2API" }),
    [string]$BuildRoot = $(Join-Path $env:LOCALAPPDATA "clade\build\aistudio")
)

$ErrorActionPreference = "Stop"
try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch {}

function Write-Step([string]$Text) {
    Write-Host ""
    Write-Host "==> $Text" -ForegroundColor Cyan
}

function Invoke-Download([string]$Url, [string]$Target) {
    if (Test-Path $Target) {
        return
    }
    Write-Host "下载 $Url"
    Invoke-WebRequest -Uri $Url -OutFile $Target -UseBasicParsing
}

function Expand-TarGz([string]$Archive, [string]$Target) {
    New-Item -ItemType Directory -Force -Path $Target | Out-Null
    & "$env:SystemRoot\System32\tar.exe" -xzf $Archive -C $Target
    if ($LASTEXITCODE -ne 0) {
        throw "解压失败：$Archive"
    }
}

$Source = (Resolve-Path $Source).Path
if (-not (Test-Path (Join-Path $Source "go.mod"))) {
    throw "找不到 AIStudio2API 源码（$Source）。设置 AISTUDIO2API_PATH 指向 AIStudio2API 仓库。"
}
$CladeRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$Output = Join-Path $CladeRoot "src-tauri\resources\aistudio2api.exe"
$DownloadDir = Join-Path $BuildRoot "downloads"
New-Item -ItemType Directory -Force -Path $DownloadDir | Out-Null

Write-Step "检查 Go"
go version
if ($LASTEXITCODE -ne 0) {
    throw "找不到 Go。需要 Go 1.27.4+（go.mod 会自动下载工具链）。"
}
$env:GOTOOLCHAIN = "auto"

Write-Step "准备 llvm-mingw"
$Toolchain = Join-Path $BuildRoot "llvm-mingw"
$Clang = Join-Path $Toolchain "bin\x86_64-w64-mingw32-clang.exe"
if (-not (Test-Path $Clang)) {
    $Zip = Join-Path $DownloadDir "llvm-mingw-ucrt-x86_64.zip"
    Invoke-Download "https://github.com/mstorsjo/llvm-mingw/releases/download/20261202/llvm-mingw-20261202-ucrt-x86_64.zip" $Zip
    Write-Host "解压 llvm-mingw"
    $Temp = Join-Path $BuildRoot "llvm-mingw.tmp"
    if (Test-Path $Temp) { Remove-Item -Recurse -Force $Temp }
    Expand-Archive -Path $Zip -DestinationPath $Temp
    $Inner = Get-ChildItem $Temp -Directory | Select-Object -First 1
    if (-not $Inner) { throw "llvm-mingw 压缩包结构不对" }
    Move-Item $Inner.FullName $Toolchain
    Remove-Item -Recurse -Force $Temp
}
$env:PATH = "$Toolchain\bin;$env:PATH"

Write-Step "准备 SpiderMonkey"
$SpiderMonkey = Join-Path $BuildRoot "spidermonkey"
if (-not (Test-Path (Join-Path $SpiderMonkey "include"))) {
    $Archive = Join-Path $DownloadDir "spidermonkey-windows-amd64.tar.gz"
    Invoke-Download "https://github.com/Mag1cFall/firefox/releases/download/v159.0-aistudio2api.3/spidermonkey-v159.0-aistudio2api.3-windows-amd64.tar.gz" $Archive
    Expand-TarGz $Archive $SpiderMonkey
}

Write-Step "准备 libwebp"
$WebP = Join-Path $BuildRoot "libwebp"
if (-not (Test-Path (Join-Path $WebP "include"))) {
    $Archive = Join-Path $DownloadDir "libwebp-windows-amd64.tar.gz"
    Invoke-Download "https://github.com/Mag1cFall/libwebp/releases/download/v1.6.0-aistudio2api.1/libwebp-v1.6.0-aistudio2api.1-windows-amd64.tar.gz" $Archive
    Expand-TarGz $Archive $WebP
}

Write-Step "检查管理端静态资源"
$Dist = Join-Path $Source "internal\webui\dist\index.html"
if (-not (Test-Path $Dist)) {
    Push-Location (Join-Path $Source "web")
    try {
        Write-Host "安装 web 依赖"
        npm ci
        if ($LASTEXITCODE -ne 0) { throw "npm ci 失败" }
        Write-Host "构建管理端"
        npm run build
        if ($LASTEXITCODE -ne 0) { throw "npm run build 失败" }
    } finally {
        Pop-Location
    }
}

Write-Step "编译 aistudio2api.exe（CLI，无桌面窗口）"
$env:CC = "x86_64-w64-mingw32-clang"
$env:CXX = "x86_64-w64-mingw32-clang++"
$env:CGO_ENABLED = "1"
$env:CGO_CPPFLAGS = "-I$SpiderMonkey\include -I$WebP\include"
$env:CGO_LDFLAGS = "-L$SpiderMonkey\lib -L$WebP\lib"
Push-Location $Source
try {
    go build -trimpath -buildvcs=false -o $Output ./cmd/aistudio2api
    if ($LASTEXITCODE -ne 0) { throw "go build 失败" }
} finally {
    Pop-Location
}

if (-not (Test-Path $Output)) {
    throw "构建结束但没有找到 $Output"
}
$Size = [math]::Round((Get-Item $Output).Length / 1MB, 1)
Write-Host ""
Write-Host "完成：$Output（$Size MB）" -ForegroundColor Green
