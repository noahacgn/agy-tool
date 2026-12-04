use crate::asar::{repack_asar_in_memory, AsarArchive};
use crate::patcher::{app_backup_dir, local_appdata_dir, write_backup_file, ContextMode};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tungstenite::Message;

pub const AGY_HUD_JS: &str = include_str!("assets/agy-hud.js");
pub const AGY_HUD_MAIN_JS: &str = include_str!("assets/agy-hud-main.js");

const LEGACY_FILES: &[&str] = &[
    "dist/meter-main.js",
    "dist/meter-core.js",
    "dist/meter-renderer.js",
    "dist/meter-collector.js",
    "dist/attachment_scan.py",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HudInstallState {
    NotFound,
    Stock,
    LegacyTopBarInstalled,
    AgyComposerHudInstalled,
}

impl HudInstallState {
    pub fn label(&self) -> &'static str {
        match self {
            HudInstallState::NotFound => "未找到 app.asar",
            HudInstallState::Stock => "官方原版 (未注入 HUD)",
            HudInstallState::LegacyTopBarInstalled => "检测到旧版顶栏插件 (待清理迁移)",
            HudInstallState::AgyComposerHudInstalled => "已注入底部 Composer HUD (Request Review 左侧)",
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct HudInspection {
    pub asar_path: PathBuf,
    pub bak_path: PathBuf,
    pub asar_exists: bool,
    pub bak_exists: bool,
    /// 本次扫描检测到旧版或同版本号热更新后的 app.asar.bak 已过期，已自动刷新
    pub bak_auto_refreshed: bool,
    pub app_version: String,
    pub state: HudInstallState,
    pub cdp_port: Option<u16>,
    pub show_ctx_text: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HudLiveCtxText {
    show: bool,
    explicit_storage: bool,
}

pub fn hud_prefs_path() -> PathBuf {
    crate::patcher::user_home_dir()
        .join(".gemini")
        .join("agy-hud.json")
}

fn read_saved_hud_show_ctx_text_from(path: &Path) -> Option<bool> {
    let raw = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    v.get("showCtxText").and_then(|x| x.as_bool())
}

fn save_hud_show_ctx_text_to(path: &Path, show: bool) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建 HUD 配置目录失败: {}", e))?;
    }
    let mut obj = fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}));
    if let Some(map) = obj.as_object_mut() {
        map.insert("showCtxText".to_string(), Value::Bool(show));
    }
    let serialized = format!(
        "{}\n",
        serde_json::to_string_pretty(&obj).map_err(|e| format!("序列化 HUD 配置失败: {}", e))?
    );
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    fs::write(&tmp, &serialized).map_err(|e| format!("写入 HUD 临时配置失败: {}", e))?;
    if fs::rename(&tmp, path).is_err() {
        fs::write(path, &serialized).map_err(|e| format!("写入 HUD 配置失败: {}", e))?;
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}

pub fn read_saved_hud_show_ctx_text() -> Option<bool> {
    read_saved_hud_show_ctx_text_from(&hud_prefs_path())
}

fn save_hud_show_ctx_text(show: bool) -> Result<(), String> {
    save_hud_show_ctx_text_to(&hud_prefs_path(), show)
}

pub fn antigravity_asar_path() -> PathBuf {
    local_appdata_dir()
        .join("Programs")
        .join("antigravity")
        .join("resources")
        .join("app.asar")
}

pub fn asar_backup_path() -> PathBuf {
    app_backup_dir().join("app.asar.bak")
}

pub fn roam_appdata_dir() -> PathBuf {
    if let Ok(p) = std::env::var("APPDATA") {
        return PathBuf::from(p);
    }
    if let Ok(home) = std::env::var("USERPROFILE") {
        return PathBuf::from(home).join("AppData").join("Roaming");
    }
    PathBuf::from("C:/Users/Administrator/AppData/Roaming")
}

pub fn detect_active_cdp_port() -> Option<u16> {
    let port_file = roam_appdata_dir()
        .join("Antigravity")
        .join("DevToolsActivePort");
    let content = fs::read_to_string(port_file).ok()?;
    let first_line = content.lines().next()?.trim();
    let port: u16 = first_line.parse().ok()?;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    if TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok() {
        Some(port)
    } else {
        None
    }
}

pub fn inspect_hud_state() -> HudInspection {
    inspect_hud_state_inner(false)
}

pub fn inspect_hud_state_synced() -> HudInspection {
    inspect_hud_state_inner(true)
}

fn inspect_hud_state_inner(sync_pref_to_disk: bool) -> HudInspection {
    let asar_path = antigravity_asar_path();
    let bak_path = asar_backup_path();
    let legacy_adj_bak = PathBuf::from(format!("{}.bak", asar_path.display()));
    let asar_exists = asar_path.exists();
    let cdp_port = detect_active_cdp_port();
    let show_ctx_text = resolve_hud_show_ctx_text(cdp_port, sync_pref_to_disk);

    if !asar_exists {
        return HudInspection {
            asar_path,
            bak_path,
            asar_exists: false,
            bak_exists: false,
            bak_auto_refreshed: false,
            app_version: String::new(),
            state: HudInstallState::NotFound,
            cdp_port,
            show_ctx_text,
            error: None,
        };
    }

    match fs::read(&asar_path) {
        Ok(raw) => match AsarArchive::parse(&raw) {
            Ok(arch) => {
                let app_version = read_asar_version(&arch);

                let has_agy_hud = arch.lookup_node("dist/agy-hud.js").is_some();
                let has_legacy = arch.lookup_node("dist/meter-renderer.js").is_some();

                let state = if has_agy_hud {
                    HudInstallState::AgyComposerHudInstalled
                } else if has_legacy {
                    HudInstallState::LegacyTopBarInstalled
                } else {
                    HudInstallState::Stock
                };

                let bak_auto_refreshed =
                    refresh_stale_asar_backup_if_needed(&raw, &arch, &bak_path);
                let legacy_bak = find_legacy_context_meter_backup(&app_version);
                let bak_exists =
                    bak_path.exists() || legacy_adj_bak.exists() || legacy_bak.is_some();

                HudInspection {
                    asar_path,
                    bak_path,
                    asar_exists: true,
                    bak_exists,
                    bak_auto_refreshed,
                    app_version,
                    state,
                    cdp_port,
                    show_ctx_text,
                    error: None,
                }
            }
            Err(e) => {
                let bak_exists = bak_path.exists();
                HudInspection {
                    asar_path,
                    bak_path,
                    asar_exists: true,
                    bak_exists,
                    bak_auto_refreshed: false,
                    app_version: String::new(),
                    state: HudInstallState::Stock,
                    cdp_port,
                    show_ctx_text,
                    error: Some(e),
                }
            }
        },
        Err(e) => {
            let bak_exists = bak_path.exists();
            HudInspection {
                asar_path,
                bak_path,
                asar_exists: true,
                bak_exists,
                bak_auto_refreshed: false,
                app_version: String::new(),
                state: HudInstallState::Stock,
                cdp_port,
                show_ctx_text,
                error: Some(format!("读取 app.asar 失败: {}", e)),
            }
        }
    }
}

fn find_legacy_context_meter_backup(version: &str) -> Option<PathBuf> {
    let dir = local_appdata_dir()
        .join("AntigravityContextMeter")
        .join("backups");
    let candidate = dir.join(format!("app-{}-base.asar", version));
    if candidate.exists() {
        return Some(candidate);
    }
    if let Ok(rd) = fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("app-") && n.ends_with("-base.asar"))
                .unwrap_or(false)
            {
                return Some(p);
            }
        }
    }
    None
}

fn read_asar_version(arch: &AsarArchive) -> String {
    arch.extract_file("package.json")
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.get("version").and_then(|s| s.as_str()).map(String::from))
        .unwrap_or_else(|| "unknown".to_string())
}

fn is_injected_hook_line(trimmed: &str) -> bool {
    matches!(
        trimmed,
        "try { require(\"./agy-hud-main\"); } catch {}"
            | "require(\"./agy-hud-main\").installAgyHud(win);"
            | "try { require(\"./meter-main\").ensureProxyEnvironment(process.env); } catch {}"
            | "try { require(\"./meter-main\").ensureProxyEnvironment(env); } catch {}"
            | "require(\"./meter-main\").installContextMeter(win);"
    )
}

/// 剥离 dist/utils.js 中旧版 antigravity-context-viewer 或已有的 agy-hud 钩子，还原出纯净源码
fn sanitize_utils_js(raw_utils: &str) -> String {
    let mut out = String::with_capacity(raw_utils.len());
    for line in raw_utils.split_inclusive('\n') {
        let trimmed = line.trim();
        if is_injected_hook_line(trimmed) {
            continue;
        }
        out.push_str(line);
    }
    out
}

/// 在 dist/utils.js 的 createWindow 中定位首次加载 URL 的调用行，并注入 agy-hud-main 钩子
fn patch_utils_js(clean_utils: &str) -> Result<String, String> {
    let eol = if clean_utils.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    let search_start = clean_utils
        .find("function createWindow(")
        .unwrap_or(0);

    let mut target_line_start: Option<usize> = None;
    let mut target_indent = "    ";
    let mut offset = search_start;

    for line in clean_utils[search_start..].split_inclusive('\n') {
        let trimmed = line.trim();
        let is_v237_anchor = trimmed.starts_with("void loadHubWindowUrl(win,")
            || trimmed.starts_with("loadHubWindowUrl(win,");
        let is_legacy_anchor = trimmed.starts_with("void win.loadURL(")
            || trimmed.starts_with("win.loadURL(");

        if is_v237_anchor || is_legacy_anchor {
            let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
            target_indent = &line[..indent_len];
            target_line_start = Some(offset);
            break;
        }
        offset += line.len();
    }

    let Some(insert_pos) = target_line_start else {
        return Err(
            "dist/utils.js 的 createWindow 中未找到 loadHubWindowUrl(win, ...) 或 win.loadURL(...) 锚点"
                .to_string(),
        );
    };

    let top_hook = format!("try {{ require(\"./agy-hud-main\"); }} catch {{}}{eol}");
    let win_hook = format!("{target_indent}require(\"./agy-hud-main\").installAgyHud(win);{eol}");

    let mut patched = String::with_capacity(clean_utils.len() + top_hook.len() + win_hook.len());
    patched.push_str(&top_hook);
    patched.push_str(&clean_utils[..insert_pos]);
    patched.push_str(&win_hook);
    patched.push_str(&clean_utils[insert_pos..]);
    Ok(patched)
}

/// 剥离 dist/preload.js 中旧版 antigravity-context-viewer 注入的 contextMeterAPI
fn sanitize_preload_js(raw_preload: &str) -> String {
    let marker = "// Context Meter v2: narrow read-only conversation scan API";
    if let Some(idx) = raw_preload.find(marker) {
        let prefix = raw_preload[..idx].trim_end();
        format!("{}\n", prefix)
    } else {
        raw_preload.to_string()
    }
}

fn is_stock_asar(arch: &AsarArchive) -> bool {
    if arch.lookup_node("dist/agy-hud.js").is_some()
        || arch.lookup_node("dist/meter-renderer.js").is_some()
    {
        return false;
    }
    if let Ok(utils_bytes) = arch.extract_file("dist/utils.js") {
        if let Ok(utils) = std::str::from_utf8(&utils_bytes) {
            if utils.lines().any(|l| is_injected_hook_line(l.trim())) {
                return false;
            }
        }
    }
    if let Ok(preload_bytes) = arch.extract_file("dist/preload.js") {
        if let Ok(preload) = std::str::from_utf8(&preload_bytes) {
            if preload.contains("// Context Meter v2: narrow read-only conversation scan API") {
                return false;
            }
        }
    }
    true
}

/// 若 backup/app.asar.bak 已存在且当前 app.asar 为官方纯净版，但内容与备份不同
/// （包括跨版本升级或同版本号热更新），自动刷新该备份为当前纯净版。
fn refresh_stale_asar_backup_if_needed(
    cur_raw: &[u8],
    cur_arch: &AsarArchive,
    bak_path: &Path,
) -> bool {
    if !bak_path.exists() || !is_stock_asar(cur_arch) {
        return false;
    }
    let matches_exact = fs::read(bak_path)
        .ok()
        .is_some_and(|bak_raw| bak_raw == cur_raw);
    if matches_exact {
        return false;
    }
    write_backup_file(bak_path, cur_raw).is_ok()
}

/// 确保拥有一份与当前客户端版本一致的纯净官方 app.asar.bak 备份，返回备份二进制内容
fn ensure_clean_asar_backup(asar_path: &Path, bak_path: &Path) -> Result<Vec<u8>, String> {
    let cur_raw = fs::read(asar_path).map_err(|e| format!("读取当前 app.asar 失败: {}", e))?;
    let cur_arch = AsarArchive::parse(&cur_raw)?;
    let cur_version = read_asar_version(&cur_arch);

    // 若当前磁盘上的 app.asar 本身就是官方纯净版，则它是最权威的基准：
    // 无论跨版本更新还是同版本号热更新，只要备份不存在或字节不同，直接同步刷新 .bak
    if is_stock_asar(&cur_arch) {
        let already_synced = bak_path.exists()
            && fs::read(bak_path)
                .ok()
                .is_some_and(|bak_raw| bak_raw == cur_raw);
        if !already_synced {
            write_backup_file(bak_path, &cur_raw)?;
        }
        return Ok(cur_raw);
    }

    let has_known_version = cur_version != "unknown";

    if has_known_version && bak_path.exists() {
        if let Ok(bak_raw) = fs::read(bak_path) {
            if let Ok(bak_arch) = AsarArchive::parse(&bak_raw) {
                let bak_version = read_asar_version(&bak_arch);
                if bak_version == cur_version {
                    // 若已存在的 .bak 意外含有旧版插件，顺手净化它
                    if !is_stock_asar(&bak_arch) {
                        let cleaned = build_clean_stock_asar(&bak_raw)?;
                        write_backup_file(bak_path, &cleaned)?;
                        return Ok(cleaned);
                    }
                    return Ok(bak_raw);
                }
            }
        }
    }

    let legacy_adj_bak = PathBuf::from(format!("{}.bak", asar_path.display()));
    if has_known_version && legacy_adj_bak.exists() {
        if let Ok(legacy_raw) = fs::read(&legacy_adj_bak) {
            if let Ok(bak_arch) = AsarArchive::parse(&legacy_raw) {
                if read_asar_version(&bak_arch) == cur_version {
                    let out = if !is_stock_asar(&bak_arch) {
                        build_clean_stock_asar(&legacy_raw)?
                    } else {
                        legacy_raw
                    };
                    write_backup_file(bak_path, &out)?;
                    return Ok(out);
                }
            }
        }
    }

    // 优先采用旧版 AntigravityContextMeter 留下的同版本官方原版 base 备份
    if has_known_version {
        if let Some(legacy_base) = find_legacy_context_meter_backup(&cur_version) {
            if let Ok(base_raw) = fs::read(&legacy_base) {
                if let Ok(base_arch) = AsarArchive::parse(&base_raw) {
                    if read_asar_version(&base_arch) == cur_version && is_stock_asar(&base_arch) {
                        write_backup_file(bak_path, &base_raw)?;
                        return Ok(base_raw);
                    }
                }
            }
        }
    }

    // 否则逆向剥离当前 app.asar 中的任何钩子，得到 100% 纯净原版并存为 .bak
    let cleaned = build_clean_stock_asar(&cur_raw)?;
    write_backup_file(bak_path, &cleaned)?;
    Ok(cleaned)
}

fn build_clean_stock_asar(source_raw: &[u8]) -> Result<Vec<u8>, String> {
    let arch = AsarArchive::parse(source_raw)?;
    let utils_raw = String::from_utf8(arch.extract_file("dist/utils.js")?)
        .map_err(|e| format!("dist/utils.js UTF-8 错误: {}", e))?;
    let preload_raw = String::from_utf8(arch.extract_file("dist/preload.js")?)
        .map_err(|e| format!("dist/preload.js UTF-8 错误: {}", e))?;

    let mut overrides = BTreeMap::new();
    overrides.insert(
        "dist/utils.js".to_string(),
        sanitize_utils_js(&utils_raw).into_bytes(),
    );
    overrides.insert(
        "dist/preload.js".to_string(),
        sanitize_preload_js(&preload_raw).into_bytes(),
    );

    let mut removals: BTreeSet<String> = LEGACY_FILES.iter().map(|s| s.to_string()).collect();
    removals.insert("dist/agy-hud-main.js".to_string());
    removals.insert("dist/agy-hud.js".to_string());

    repack_asar_in_memory(source_raw, &overrides, &removals)
}

/// 将新 HUD 写入 app.asar（同时清理旧版顶栏插件）并通过 CDP 热注入当前正在运行的窗口
pub fn install_composer_hud() -> Result<Vec<String>, String> {
    let mut logs = Vec::new();
    let asar_path = antigravity_asar_path();
    if !asar_path.exists() {
        return Err(format!("未找到目标文件: {}", asar_path.display()));
    }
    let bak_path = asar_backup_path();
    let base_raw = ensure_clean_asar_backup(&asar_path, &bak_path)?;
    logs.push(format!("✔ 已确认纯净基准备份: {}", bak_path.display()));

    let base_arch = AsarArchive::parse(&base_raw)?;
    let clean_utils = sanitize_utils_js(
        &String::from_utf8(base_arch.extract_file("dist/utils.js")?)
            .map_err(|e| e.to_string())?,
    );
    let clean_preload = sanitize_preload_js(
        &String::from_utf8(base_arch.extract_file("dist/preload.js")?)
            .map_err(|e| e.to_string())?,
    );

    let patched_utils = patch_utils_js(&clean_utils)?;

    let mut overrides = BTreeMap::new();
    overrides.insert("dist/utils.js".to_string(), patched_utils.into_bytes());
    overrides.insert("dist/preload.js".to_string(), clean_preload.into_bytes());
    overrides.insert(
        "dist/agy-hud-main.js".to_string(),
        AGY_HUD_MAIN_JS.as_bytes().to_vec(),
    );
    overrides.insert(
        "dist/agy-hud.js".to_string(),
        AGY_HUD_JS.as_bytes().to_vec(),
    );

    let removals: BTreeSet<String> = LEGACY_FILES.iter().map(|s| s.to_string()).collect();
    let new_asar = repack_asar_in_memory(&base_raw, &overrides, &removals)?;

    match write_asar_with_rename_fallback(&asar_path, &new_asar) {
        Ok(_) => {
            logs.push(format!(
                "✔ 已成功写入持久化包: {} (已剥离旧版顶栏插件并注入底部 HUD)",
                asar_path.display()
            ));
        }
        Err(e) => {
            logs.push(format!(
                "⚠ app.asar 当前被运行中的 Antigravity 进程锁定 ({})，跳过磁盘覆写，转为执行 CDP 实时热注入（关闭客户端后再次点击即可持久化写入磁盘）",
                e
            ));
        }
    }

    match hot_inject_via_cdp() {
        Ok(n) if n > 0 => {
            logs.push(format!(
                "⚡ 已通过 CDP 实时热替换 {} 个活动窗口：已清除右上角旧版插件并挂载底部 Request Review 左侧 HUD！",
                n
            ));
        }
        Ok(_) => {
            logs.push("ℹ 当前未检测到活动聊天页面，下次启动 Antigravity 时自动生效".to_string());
        }
        Err(e) => {
            logs.push(format!("ℹ CDP 实时热注入未连接 ({})，重启客户端后生效", e));
        }
    }

    Ok(logs)
}

/// 还原 app.asar 至 100% 官方纯净状态，并通过 CDP 立即卸载页面上的 HUD
pub fn restore_stock_asar() -> Result<Vec<String>, String> {
    let mut logs = Vec::new();
    let asar_path = antigravity_asar_path();
    if !asar_path.exists() {
        return Err(format!("未找到目标文件: {}", asar_path.display()));
    }
    let bak_path = asar_backup_path();
    let clean_raw = ensure_clean_asar_backup(&asar_path, &bak_path)?;

    match write_asar_with_rename_fallback(&asar_path, &clean_raw) {
        Ok(_) => logs.push(format!("✔ 已还原官方纯净 app.asar: {}", asar_path.display())),
        Err(e) => logs.push(format!(
            "⚠ app.asar 被进程锁定暂时无法覆写磁盘 ({})，请关闭客户端后重试磁盘还原",
            e
        )),
    }

    if let Ok(n) = hot_remove_via_cdp() {
        if n > 0 {
            logs.push(format!("⚡ 已通过 CDP 从 {} 个运行中窗口实时卸载全部 HUD 组件", n));
        }
    }
    Ok(logs)
}

fn write_asar_with_rename_fallback(target: &Path, data: &[u8]) -> Result<(), String> {
    if fs::write(target, data).is_ok() {
        return Ok(());
    }
    // Windows 下若文件正被 Electron 以 FILE_SHARE_DELETE 打开，尝试先 rename 为临时名再写入新文件
    let stale_tmp = PathBuf::from(format!("{}.stale_running", target.display()));
    let _ = fs::remove_file(&stale_tmp);
    if fs::rename(target, &stale_tmp).is_ok() {
        match fs::write(target, data) {
            Ok(_) => {
                let _ = fs::remove_file(&stale_tmp);
                return Ok(());
            }
            Err(e) => {
                let _ = fs::rename(&stale_tmp, target);
                return Err(e.to_string());
            }
        }
    }
    Err("EBUSY / 文件被进程独占锁定".to_string())
}

// ============================================================================
// Chrome DevTools Protocol (CDP) 实时热注入与卸载
// ============================================================================

fn fetch_cdp_targets(port: u16) -> Result<Vec<Value>, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(1200))
        .map_err(|e| format!("连接 CDP 端口 {} 失败: {}", port, e))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(1000)));

    let req = format!(
        "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
        port
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("发送 CDP 请求失败: {}", e))?;

    let mut resp = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                resp.extend_from_slice(&buf[..n]);
                if let Some(pos) = resp.windows(4).position(|w| w == b"\r\n\r\n") {
                    let body = &resp[pos + 4..];
                    if let (Some(s), Some(e)) = (
                        body.iter().position(|&b| b == b'['),
                        body.iter().rposition(|&b| b == b']'),
                    ) {
                        if let Ok(parsed) = serde_json::from_slice::<Vec<Value>>(&body[s..=e]) {
                            return Ok(parsed);
                        }
                    }
                }
            }
            Err(_) => break,
        }
    }

    let text = String::from_utf8_lossy(&resp);
    let body = text
        .split_once("\r\n\r\n")
        .map(|x| x.1)
        .unwrap_or(&text)
        .trim();

    let json_start = body.find('[').ok_or("CDP /json/list 未返回 JSON 数组")?;
    let json_end = body.rfind(']').ok_or("CDP /json/list JSON 不完整")?;
    serde_json::from_str(&body[json_start..=json_end])
        .map_err(|e| format!("解析 CDP JSON 失败: {}", e))
}

fn eval_js_on_ws(ws_url: &str, expression: &str) -> Result<Value, String> {
    let (mut socket, _resp) =
        tungstenite::connect(ws_url).map_err(|e| format!("WebSocket 连接失败: {}", e))?;
    if let tungstenite::stream::MaybeTlsStream::Plain(tcp) = socket.get_mut() {
        let _ = tcp.set_read_timeout(Some(Duration::from_millis(1200)));
        let _ = tcp.set_write_timeout(Some(Duration::from_millis(1200)));
    }

    let payload = json!({
        "id": 1,
        "method": "Runtime.evaluate",
        "params": {
            "expression": expression,
            "returnByValue": true,
            "awaitPromise": false
        }
    });
    socket
        .send(Message::Text(payload.to_string()))
        .map_err(|e| format!("WebSocket 发送失败: {}", e))?;

    for _ in 0..16 {
        let msg = socket
            .read()
            .map_err(|e| format!("WebSocket 读取失败: {}", e))?;
        if let Message::Text(txt) = msg {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                if v.get("id").and_then(|i| i.as_i64()) == Some(1) {
                    let _ = socket.close(None);
                    return Ok(v);
                }
            }
        }
    }
    let _ = socket.close(None);
    Err("等待 Runtime.evaluate 响应超时".to_string())
}

pub fn detect_configured_ctx_cap() -> u32 {
    let home = crate::patcher::user_home_dir();
    let cfg_path = home.join(".gemini").join("config").join("config.json");
    if let Ok(s) = fs::read_to_string(cfg_path) {
        if let Ok(v) = serde_json::from_str::<Value>(&s) {
            if let Some(cw) = v.get("contextWindow").and_then(|x| x.as_str()) {
                return match cw.to_ascii_uppercase().as_str() {
                    "900K" | "1M" => 983040,
                    "512K" => 512000,
                    _ => 0,
                };
            }
        }
    }
    0
}

pub fn set_hud_context_cap_via_cdp(mode: ContextMode) -> Result<usize, String> {
    let cap: u32 = match mode {
        ContextMode::Stock => 0,
        ContextMode::Unlock512K => 512000,
        ContextMode::Unlock900K => 983040,
    };
    let port = detect_active_cdp_port().ok_or("未检测到运行中的 DevToolsActivePort")?;
    let targets = fetch_cdp_targets(port)?;
    let mut updated = 0usize;
    let js = format!(
        "(() => {{ try {{ if ({cap} > 0) localStorage.setItem('agy-hud-ctx-cap', '{cap}'); else localStorage.removeItem('agy-hud-ctx-cap'); globalThis.__AGY_HUD__?.setContextCap?.({cap}); return true; }} catch {{ return false; }} }})()"
    );
    for t in targets {
        let is_page = t.get("type").and_then(|v| v.as_str()) == Some("page");
        let url = t.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let Some(ws_url) = t.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) else {
            continue;
        };
        if is_page && url.starts_with("https://127.0.0.1:") {
            if eval_js_on_ws(ws_url, &js).is_ok() {
                updated += 1;
            }
        }
    }
    Ok(updated)
}

const READ_SHOW_CTX_TEXT_JS: &str = r#"(() => {
    try {
        const snap = globalThis.__AGY_HUD__?.snapshot?.();
        const raw = localStorage.getItem('agy-hud-show-ctx-text');
        const hasStorage = raw === '1' || raw === '0';
        const fromStorage = raw === '1' ? true : raw === '0' ? false : null;
        if (snap && typeof snap.showCtxText === 'boolean') {
            return {
                mounted: true,
                explicitStorage: hasStorage,
                show: hasStorage ? fromStorage : snap.showCtxText
            };
        }
        if (hasStorage) {
            return { mounted: false, explicitStorage: true, show: fromStorage };
        }
        return null;
    } catch {
        return null;
    }
})()"#;

fn parse_live_ctx_text_result(resp: &Value) -> Option<(bool, HudLiveCtxText)> {
    let val = resp.pointer("/result/result/value")?;
    let show = val.get("show").and_then(|x| x.as_bool())?;
    let mounted = val.get("mounted").and_then(|x| x.as_bool()).unwrap_or(false);
    let explicit_storage = val
        .get("explicitStorage")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    Some((
        mounted,
        HudLiveCtxText {
            show,
            explicit_storage,
        },
    ))
}

fn read_hud_ctx_text_via_cdp_on_port(port: u16) -> Option<HudLiveCtxText> {
    let targets = fetch_cdp_targets(port).ok()?;
    let mut fallback = None;
    for t in targets {
        let is_page = t.get("type").and_then(|v| v.as_str()) == Some("page");
        let url = t.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let Some(ws_url) = t.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) else {
            continue;
        };
        if is_page && url.starts_with("https://127.0.0.1:") {
            if let Ok(resp) = eval_js_on_ws(ws_url, READ_SHOW_CTX_TEXT_JS) {
                if let Some((mounted, live)) = parse_live_ctx_text_result(&resp) {
                    if mounted {
                        return Some(live);
                    }
                    if fallback.is_none() {
                        fallback = Some(live);
                    }
                }
            }
        }
    }
    fallback
}

fn resolve_hud_show_ctx_text(cdp_port: Option<u16>, sync_disk: bool) -> bool {
    if let Some(port) = cdp_port {
        if let Some(live) = read_hud_ctx_text_via_cdp_on_port(port) {
            if sync_disk
                && live.explicit_storage
                && read_saved_hud_show_ctx_text() != Some(live.show)
            {
                let _ = save_hud_show_ctx_text(live.show);
            }
            return live.show;
        }
    }
    read_saved_hud_show_ctx_text().unwrap_or(false)
}

pub fn sync_hud_show_ctx_text(cdp_port: Option<u16>) -> bool {
    resolve_hud_show_ctx_text(cdp_port, true)
}

pub fn hot_inject_via_cdp() -> Result<usize, String> {
    let port = detect_active_cdp_port().ok_or("未检测到运行中的 DevToolsActivePort")?;
    let targets = fetch_cdp_targets(port)?;
    let cap = detect_configured_ctx_cap();
    let show_seed = match read_saved_hud_show_ctx_text() {
        Some(true) => {
            "if (localStorage.getItem('agy-hud-show-ctx-text') === null) localStorage.setItem('agy-hud-show-ctx-text', '1');"
        }
        Some(false) => {
            "if (localStorage.getItem('agy-hud-show-ctx-text') === null) localStorage.setItem('agy-hud-show-ctx-text', '0');"
        }
        None => "",
    };
    let payload_js = format!(
        "(() => {{ try {{ if ({cap} > 0) localStorage.setItem('agy-hud-ctx-cap', '{cap}'); else localStorage.removeItem('agy-hud-ctx-cap'); {show_seed} }} catch {{}} }})();\n{}",
        AGY_HUD_JS
    );
    let mut injected = 0usize;

    for t in targets {
        let is_page = t.get("type").and_then(|v| v.as_str()) == Some("page");
        let url = t.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let Some(ws_url) = t.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) else {
            continue;
        };
        if is_page && url.starts_with("https://127.0.0.1:") {
            if eval_js_on_ws(ws_url, &payload_js).is_ok() {
                injected += 1;
            }
        }
    }
    Ok(injected)
}

fn set_hud_ctx_text_via_cdp(show: bool) -> Result<usize, String> {
    let port = detect_active_cdp_port().ok_or("未检测到运行中的 DevToolsActivePort")?;
    let targets = fetch_cdp_targets(port)?;
    let mut updated = 0usize;
    let js = format!(
        "(() => {{ try {{ localStorage.setItem('agy-hud-show-ctx-text', '{}'); globalThis.__AGY_HUD__?.setShowContextText?.({}); return true; }} catch {{ return false; }} }})()",
        if show { "1" } else { "0" },
        if show { "true" } else { "false" }
    );
    for t in targets {
        let is_page = t.get("type").and_then(|v| v.as_str()) == Some("page");
        let url = t.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let Some(ws_url) = t.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) else {
            continue;
        };
        if is_page && url.starts_with("https://127.0.0.1:") {
            if eval_js_on_ws(ws_url, &js).is_ok() {
                updated += 1;
            }
        }
    }
    Ok(updated)
}

pub fn apply_hud_show_ctx_text(show: bool) -> (Result<(), String>, Result<usize, String>) {
    let save_res = save_hud_show_ctx_text(show);
    let cdp_res = set_hud_ctx_text_via_cdp(show);
    (save_res, cdp_res)
}

pub fn hot_remove_via_cdp() -> Result<usize, String> {
    let port = detect_active_cdp_port().ok_or("未检测到运行中的 DevToolsActivePort")?;
    let targets = fetch_cdp_targets(port)?;
    let mut removed = 0usize;
    let cleanup_js = r#"(() => {
        try { globalThis.__AGY_HUD__?.dispose?.(); } catch {}
        try { globalThis.__AGContextMeter?.dispose?.(); } catch {}
        try { document.getElementById('agy-composer-hud')?.remove?.(); } catch {}
        try { document.getElementById('ag-context-meter')?.remove?.(); } catch {}
        try { document.getElementById('ag-wco-spacer')?.remove?.(); } catch {}
        try { document.getElementById('ag-topbar-host-fix')?.remove?.(); } catch {}
        return true;
    })()"#;

    for t in targets {
        let is_page = t.get("type").and_then(|v| v.as_str()) == Some("page");
        let url = t.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let Some(ws_url) = t.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) else {
            continue;
        };
        if is_page && url.starts_with("https://127.0.0.1:") {
            if eval_js_on_ws(ws_url, cleanup_js).is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_and_sanitize_v237_load_hub_window_url() {
        let sample = concat!(
            "\"use strict\";\n",
            "async function invokeWindowLoadUrl(win, url) {\n",
            "    await win.loadURL(url);\n",
            "}\n",
            "function createWindow(url, storageManager, options) {\n",
            "    win.loadURL = (targetUrl, options) => hubWcv.webContents.loadURL(targetUrl, options);\n",
            "    const skipBootstrapMint = Boolean(options?.partition || options?.navigationPolicy);\n",
            "    void loadHubWindowUrl(win, url, { skipBootstrapMint });\n",
            "    return win;\n",
            "}\n",
        );

        let patched = patch_utils_js(sample).expect("v2.37.0 应匹配 loadHubWindowUrl 锚点");
        assert!(patched.starts_with("try { require(\"./agy-hud-main\"); } catch {}\n"));
        assert!(patched.contains(
            "    require(\"./agy-hud-main\").installAgyHud(win);\n    void loadHubWindowUrl(win, url, { skipBootstrapMint });\n"
        ));
        // 确保不会误注入到 invokeWindowLoadUrl 中
        assert_eq!(patched.matches("installAgyHud(win)").count(), 1);
        assert_eq!(sanitize_utils_js(&patched), sample);
    }

    #[test]
    fn patch_and_sanitize_legacy_win_load_url_crlf() {
        let sample = concat!(
            "\"use strict\";\r\n",
            "function createWindow(url) {\r\n",
            "    void win.loadURL(url);\r\n",
            "    return win;\r\n",
            "}\r\n",
        );

        let patched = patch_utils_js(sample).expect("旧版应匹配 win.loadURL 锚点");
        assert!(patched.starts_with("try { require(\"./agy-hud-main\"); } catch {}\r\n"));
        assert!(patched.contains(
            "    require(\"./agy-hud-main\").installAgyHud(win);\r\n    void win.loadURL(url);\r\n"
        ));
        assert_eq!(sanitize_utils_js(&patched), sample);
    }

    #[test]
    fn patch_errors_when_no_anchor() {
        let sample = "function createWindow(url) {\n    return win;\n}\n";
        assert!(patch_utils_js(sample).is_err());
    }

    #[test]
    fn roundtrip_installed_asar_in_memory() {
        let asar_path = antigravity_asar_path();
        if !asar_path.exists() {
            return;
        }
        let raw = fs::read(&asar_path).expect("读取本机 app.asar");
        let arch = AsarArchive::parse(&raw).expect("解析本机 app.asar");
        let clean_utils = sanitize_utils_js(
            &String::from_utf8(arch.extract_file("dist/utils.js").expect("提取 dist/utils.js"))
                .expect("UTF-8"),
        );
        let patched_utils = patch_utils_js(&clean_utils).expect("适配当前客户端 dist/utils.js 锚点");
        assert_eq!(patched_utils.matches("installAgyHud(win)").count(), 1);
        assert_eq!(sanitize_utils_js(&patched_utils), clean_utils);

        let mut overrides = BTreeMap::new();
        overrides.insert("dist/utils.js".to_string(), patched_utils.into_bytes());
        overrides.insert(
            "dist/agy-hud-main.js".to_string(),
            AGY_HUD_MAIN_JS.as_bytes().to_vec(),
        );
        overrides.insert("dist/agy-hud.js".to_string(), AGY_HUD_JS.as_bytes().to_vec());
        let removals: BTreeSet<String> = LEGACY_FILES.iter().map(|s| s.to_string()).collect();

        let repacked = repack_asar_in_memory(&raw, &overrides, &removals).expect("重打包 ASAR");
        let repacked_arch = AsarArchive::parse(&repacked).expect("解析重打包后的 ASAR");
        assert!(repacked_arch.lookup_node("dist/agy-hud-main.js").is_some());
        assert!(repacked_arch.lookup_node("dist/agy-hud.js").is_some());

        let cleaned_asar = build_clean_stock_asar(&repacked).expect("剥离还原 ASAR");
        let cleaned_arch = AsarArchive::parse(&cleaned_asar).expect("解析还原后的 ASAR");
        assert!(cleaned_arch.lookup_node("dist/agy-hud-main.js").is_none());
        assert!(cleaned_arch.lookup_node("dist/agy-hud.js").is_none());
        let restored_utils =
            String::from_utf8(cleaned_arch.extract_file("dist/utils.js").unwrap()).unwrap();
        assert_eq!(restored_utils, clean_utils);
    }

    #[test]
    fn hud_pref_roundtrip_preserves_other_fields() {
        let dir = std::env::temp_dir().join(format!("agy_hud_pref_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("agy-hud.json");

        assert_eq!(read_saved_hud_show_ctx_text_from(&path), None);

        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, "{\"customFlag\":42}\n").unwrap();
        save_hud_show_ctx_text_to(&path, true).expect("保存 true 失败");
        assert_eq!(read_saved_hud_show_ctx_text_from(&path), Some(true));

        let raw: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw.get("customFlag").and_then(|v| v.as_i64()), Some(42));
        assert_eq!(raw.get("showCtxText").and_then(|v| v.as_bool()), Some(true));

        save_hud_show_ctx_text_to(&path, false).expect("保存 false 失败");
        assert_eq!(read_saved_hud_show_ctx_text_from(&path), Some(false));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_live_ctx_text_cdp_payload() {
        let mounted_resp = json!({
            "id": 1,
            "result": {
                "result": {
                    "type": "object",
                    "value": {
                        "mounted": true,
                        "explicitStorage": true,
                        "show": true
                    }
                }
            }
        });
        assert_eq!(
            parse_live_ctx_text_result(&mounted_resp),
            Some((
                true,
                HudLiveCtxText {
                    show: true,
                    explicit_storage: true
                }
            ))
        );

        let null_resp = json!({
            "id": 1,
            "result": {
                "result": {
                    "type": "object",
                    "subtype": "null",
                    "value": null
                }
            }
        });
        assert_eq!(parse_live_ctx_text_result(&null_resp), None);
    }

    fn build_fake_asar(version: &str, utils_js: &str, preload_js: &str) -> Vec<u8> {
        let pkg = format!("{{\"name\":\"antigravity\",\"version\":\"{}\"}}\n", version);
        let mut payload = Vec::new();
        let pkg_off = payload.len();
        payload.extend_from_slice(pkg.as_bytes());
        let utils_off = payload.len();
        payload.extend_from_slice(utils_js.as_bytes());
        let preload_off = payload.len();
        payload.extend_from_slice(preload_js.as_bytes());

        let header = json!({
            "files": {
                "package.json": {
                    "size": pkg.len(),
                    "offset": pkg_off.to_string(),
                },
                "dist": {
                    "files": {
                        "utils.js": {
                            "size": utils_js.len(),
                            "offset": utils_off.to_string(),
                        },
                        "preload.js": {
                            "size": preload_js.len(),
                            "offset": preload_off.to_string(),
                        }
                    }
                }
            }
        });
        let header_bytes = serde_json::to_vec(&header).unwrap();
        let padded_json_len = (header_bytes.len() + 3) & !3;
        let header_size = padded_json_len + 8;

        let mut out = Vec::with_capacity(8 + header_size + payload.len());
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&(header_size as u32).to_le_bytes());
        out.extend_from_slice(&((header_size - 4) as u32).to_le_bytes());
        out.extend_from_slice(&(header_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&header_bytes);
        out.resize(16 + padded_json_len, 0);
        out.extend_from_slice(&payload);
        out
    }

    #[test]
    fn asar_backup_auto_refreshes_on_version_upgrade_and_same_version_hotfix() {
        let dir = std::env::temp_dir().join(format!("agy_asar_bak_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let asar_path = dir.join("app.asar");
        let bak_path = dir.join("app.asar.bak");

        let stock_utils_v237 = "function createWindow(url) {\n    void loadHubWindowUrl(win, url);\n}\n";
        let stock_utils_v238 = "function createWindow(url) {\n    // v2.38\n    void loadHubWindowUrl(win, url);\n}\n";
        let stock_utils_v238_hotfix = "function createWindow(url) {\n    // v2.38 hotfix\n    void loadHubWindowUrl(win, url);\n}\n";
        let stock_preload = "module.exports = {};\n";

        let asar_v237 = build_fake_asar("2.37.0", stock_utils_v237, stock_preload);
        let asar_v238 = build_fake_asar("2.38.0", stock_utils_v238, stock_preload);
        let asar_v238_hotfix = build_fake_asar("2.38.0", stock_utils_v238_hotfix, stock_preload);

        // 1. 跨版本升级 (2.37.0 -> 2.38.0)：扫描自动刷新旧 app.asar.bak
        fs::write(&bak_path, &asar_v237).unwrap();
        let arch_v238 = AsarArchive::parse(&asar_v238).unwrap();
        assert!(refresh_stale_asar_backup_if_needed(&asar_v238, &arch_v238, &bak_path));
        assert_eq!(fs::read(&bak_path).unwrap(), asar_v238);
        // 再次扫描完全一致时不再重复写入
        assert!(!refresh_stale_asar_backup_if_needed(&asar_v238, &arch_v238, &bak_path));

        // 2. 同版本号热更新 (2.38.0 -> 2.38.0 内容变更)：扫描与 ensure_clean_asar_backup 都能自动刷新
        let arch_hotfix = AsarArchive::parse(&asar_v238_hotfix).unwrap();
        assert!(refresh_stale_asar_backup_if_needed(
            &asar_v238_hotfix,
            &arch_hotfix,
            &bak_path
        ));
        assert_eq!(fs::read(&bak_path).unwrap(), asar_v238_hotfix);

        fs::write(&bak_path, &asar_v238).unwrap();
        fs::write(&asar_path, &asar_v238_hotfix).unwrap();
        let ensured = ensure_clean_asar_backup(&asar_path, &bak_path).unwrap();
        assert_eq!(ensured, asar_v238_hotfix);
        assert_eq!(fs::read(&bak_path).unwrap(), asar_v238_hotfix);

        // 3. 若当前 app.asar 已注入 HUD，扫描绝不会把带注入的内容写进 .bak
        let patched_utils = patch_utils_js(stock_utils_v238_hotfix).unwrap();
        let mut overrides = BTreeMap::new();
        overrides.insert("dist/utils.js".to_string(), patched_utils.into_bytes());
        overrides.insert("dist/agy-hud.js".to_string(), b"// hud".to_vec());
        let injected_asar =
            repack_asar_in_memory(&asar_v238_hotfix, &overrides, &BTreeSet::new()).unwrap();
        let arch_injected = AsarArchive::parse(&injected_asar).unwrap();
        assert!(!is_stock_asar(&arch_injected));
        assert!(!refresh_stale_asar_backup_if_needed(
            &injected_asar,
            &arch_injected,
            &bak_path
        ));
        assert_eq!(fs::read(&bak_path).unwrap(), asar_v238_hotfix);

        let _ = fs::remove_dir_all(&dir);
    }
}
