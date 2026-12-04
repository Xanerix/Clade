use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use anyhow::{Context, Result};

/// clade 网关访问 Antigravity 上游时用的本机 Go 转发进程。
///
/// 目的：让 TLS ClientHello 由 Go 的 `crypto/tls` 生成，与真实 agy（Go 编译）一致，
/// 并去掉 reqwest 自动补的 `Accept: */*`（真实 agy 不发这个头）。
/// sidecar 只转发 Authorization / Content-Type / User-Agent，固定补 `Accept-Encoding: gzip`。
pub struct AgySidecar {
    child: Child,
    port: u16,
}

impl AgySidecar {
    /// 启动 sidecar。`proxy` 是上游 HTTP 代理地址，`None` 表示直连。
    pub fn start(proxy: Option<&str>) -> Result<Self> {
        let exe = find_sidecar().context("找不到 agy-proxy.exe")?;
        let mut cmd = Command::new(&exe);
        cmd.arg("--listen").arg("127.0.0.1:0");
        if let Some(p) = proxy.filter(|p| !p.trim().is_empty()) {
            cmd.arg("--proxy").arg(p);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW：不要把 sidecar 的控制台窗口弹出来
            cmd.creation_flags(0x0800_0000);
        }
        let mut child = cmd.spawn().with_context(|| format!("启动 {} 失败", exe.display()))?;
        let stdout = child.stdout.take().context("sidecar 没有 stdout")?;
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).context("读取 sidecar 端口失败")?;
        let port = line
            .trim()
            .strip_prefix("PORT ")
            .and_then(|s| s.trim().parse::<u16>().ok())
            .with_context(|| format!("sidecar 端口输出不对：{line:?}"))?;
        // 端口之后 stdout 不再有输出，关掉读端避免占用句柄。
        // 注意：child.stdin 必须保持打开并由 Child 持有（不能在此 drop），
        // sidecar 靠读 stdin EOF 感知父进程退出；若提前关闭写端会导致 sidecar 立刻退出。
        drop(reader);
        Ok(Self { child, port })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for AgySidecar {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 按优先级查找 agy-proxy.exe：
/// 1. 环境变量 `CLADE_AGY_SIDECAR`
/// 2. exe 同目录
/// 3. exe 同目录的 `resources/`（Tauri 打包）
/// 4. 开发模式：`target/<profile>/` 往上两级到 `src-tauri/resources/`
pub fn find_sidecar() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("CLADE_AGY_SIDECAR") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let candidates = [
        dir.join("agy-proxy.exe"),
        dir.join("resources").join("agy-proxy.exe"),
        dir.join("..").join("..").join("resources").join("agy-proxy.exe"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}
