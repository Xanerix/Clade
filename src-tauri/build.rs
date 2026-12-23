fn main() {
    // `tauri build --config src-tauri/tauri.bundle.conf.json` 会通过 `--bins` 在同一次 Cargo
    // 构建里同时产出 `clade-gui.exe` 与 `clade.exe`，无需提前单跑一轮 `cargo build --bin clade`。
    // 但 `tauri-build` 会提前在 build.rs 阶段校验并监听 `bundle.resources` 里的路径：
    // 1) 干净构建时 `target/release/clade.exe` 尚未生成，会导致 canonicalize 失败；
    // 2) 发出 `cargo:rerun-if-changed` 后，同次构建更新 `clade.exe` 或 `go build` 重写
    //    `agy-proxy.exe` 都会让下一次构建把 build.rs 和整个 clade_lib 判脏重编。
    // `bundle.resources` 仅用于 NSIS/MSI 打包（运行期 sidecar 由 `agy_sidecar::find_sidecar`
    // 直接按多路径查找），因此仅在 build.rs 进程内剥离 `TAURI_CONFIG` 中的 `bundle.resources`，
    // 不影响 Tauri CLI 后续打包阶段读取完整资源清单。
    if let Ok(raw) = std::env::var("TAURI_CONFIG")
        && let Ok(mut cfg) = serde_json::from_str::<serde_json::Value>(&raw)
        && cfg
            .get_mut("bundle")
            .and_then(|b| b.as_object_mut())
            .and_then(|b| b.remove("resources"))
            .is_some()
    {
        // SAFETY: build.rs 入口单线程执行，此处仅修改当前子进程环境变量供 `tauri_build::build()` 读取。
        unsafe {
            std::env::set_var("TAURI_CONFIG", cfg.to_string());
        }
    }

    tauri_build::build()
}
