use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use anyhow::{Context, Result, bail};

/// sidecar 启动握手等待端口输出的最长时间。
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

/// clade 网关访问 Antigravity 上游时用的本机 Go 转发进程。
///
/// 目的：让 TLS ClientHello 由 Go 的 `crypto/tls` 生成，与真实 agy（Go 编译）一致，
/// 并去掉 reqwest 自动补的 `Accept: */*`（真实 agy 不发这个头）。
/// sidecar 只转发 Authorization / Content-Type / User-Agent，固定补 `Accept-Encoding: gzip`。
pub struct AgySidecar {
    child: Mutex<Child>,
    port: u16,
    token: String,
    #[cfg(windows)]
    _job: Option<KillOnCloseJob>,
}

/// 保证启动中途失败或超时时自动清理已 spawn 的子进程，防止孤儿残留。
struct StartupChildGuard(Option<Child>);

impl Drop for StartupChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[cfg(windows)]
struct KillOnCloseJob(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for KillOnCloseJob {}
#[cfg(windows)]
unsafe impl Sync for KillOnCloseJob {}

#[cfg(windows)]
impl Drop for KillOnCloseJob {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
fn attach_kill_on_close_job(child: &Child) -> Option<KillOnCloseJob> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let guard = KillOnCloseJob(job);
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok == 0 {
            return None;
        }
        let proc_handle = child.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
        if AssignProcessToJobObject(job, proc_handle) == 0 {
            return None;
        }
        Some(guard)
    }
}

impl AgySidecar {
    /// 启动 sidecar。`proxy` 是上游 HTTP 代理地址，`None` 表示直连。
    pub fn start(proxy: Option<&str>) -> Result<Self> {
        let exe = find_sidecar().context("找不到 agy-proxy.exe")?;
        Self::start_exe(exe, proxy)
    }

    #[cfg(test)]
    pub(crate) fn start_with_exe(exe: PathBuf, proxy: Option<&str>) -> Result<Self> {
        Self::start_exe(exe, proxy)
    }

    fn start_exe(exe: PathBuf, proxy: Option<&str>) -> Result<Self> {
        let token = uuid::Uuid::new_v4().simple().to_string();

        let mut cmd = Command::new(&exe);
        cmd.arg("--listen").arg("127.0.0.1:0");
        cmd.env("CLADE_SIDECAR_TOKEN", &token);
        if let Some(p) = proxy.filter(|p| !p.trim().is_empty()) {
            // 通过环境变量传递代理地址，避免代理凭据暴露在进程命令行参数里。
            cmd.env("CLADE_SIDECAR_PROXY", p.trim());
        } else {
            cmd.env_remove("CLADE_SIDECAR_PROXY");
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

        let child = cmd.spawn().with_context(|| format!("启动 {} 失败", exe.display()))?;
        let mut guard = StartupChildGuard(Some(child));

        #[cfg(windows)]
        let job = guard.0.as_ref().and_then(attach_kill_on_close_job);

        let stdout = guard
            .0
            .as_mut()
            .and_then(|c| c.stdout.take())
            .context("sidecar 没有 stdout")?;

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let res = reader.read_line(&mut line).map(|_| line);
            // 端口之后 stdout 不再有输出，reader 随线程结束关闭读端。
            let _ = tx.send(res);
        });

        let line = match rx.recv_timeout(STARTUP_TIMEOUT) {
            Ok(Ok(l)) => l,
            Ok(Err(e)) => return Err(e).context("读取 sidecar 端口失败"),
            Err(_) => bail!("等待 agy-proxy 启动超时（{} 秒）", STARTUP_TIMEOUT.as_secs()),
        };

        let port = line
            .trim()
            .strip_prefix("PORT ")
            .and_then(|s| s.trim().parse::<u16>().ok())
            .with_context(|| format!("sidecar 端口输出不对：{line:?}"))?;

        let child = guard.0.take().unwrap();
        // 注意：child.stdin 必须保持打开并由 Child 持有，
        // sidecar 靠读 stdin EOF 感知父进程退出；若提前关闭写端会导致 sidecar 立刻退出。
        Ok(Self {
            child: Mutex::new(child),
            port,
            token,
            #[cfg(windows)]
            _job: job,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// 检查 sidecar 子进程是否仍在运行。
    pub fn is_alive(&self) -> bool {
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        matches!(child.try_wait(), Ok(None))
    }
}

impl Drop for AgySidecar {
    fn drop(&mut self) {
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        let _ = child.kill();
        let _ = child.wait();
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
