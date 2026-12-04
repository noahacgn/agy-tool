use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const CREATE_NO_WINDOW: u32 = 0x08000000;

#[derive(Debug, Clone, Default)]
pub struct PromptPatch {
    pub name: String,
    /// 槽位名 (如 "system_prompts/guidelines.tmpl") -> 目标全文 ("" 表示清空该模板)
    pub slots: BTreeMap<String, String>,
}

impl PromptPatch {
    pub fn stock() -> Self {
        Self::default()
    }
}

pub fn normalize_slot_key(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    while s.starts_with('/') {
        s.remove(0);
    }
    let full_prefix = "google3/third_party/jetski/prompt/template_provider/templates/";
    if let Some(rest) = s.strip_prefix(full_prefix) {
        s = rest.to_string();
    }
    if !s.starts_with("system_prompts/") {
        s = format!("system_prompts/{}", s);
    }
    if !s.ends_with(".tmpl") {
        s.push_str(".tmpl");
    }
    s
}

pub fn display_slot_name(short_name: &str) -> &str {
    short_name
        .strip_prefix("system_prompts/")
        .unwrap_or(short_name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContextMode {
    Stock,
    Unlock512K,
    Unlock900K,
}

impl ContextMode {
    pub fn label(&self) -> &'static str {
        match self {
            ContextMode::Stock => "官方默认",
            ContextMode::Unlock512K => "已解锁 512K 上下文",
            ContextMode::Unlock900K => "已解锁 900K / 1M 上下文",
        }
    }

    pub fn from_cli_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "restore" | "stock" | "reset" | "default" => Some(ContextMode::Stock),
            "512k" | "512" => Some(ContextMode::Unlock512K),
            "900k" | "1m" | "900" | "max" => Some(ContextMode::Unlock900K),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ContextSignature {
    pub id: &'static str,
    pub desc: &'static str,
    pub stock_hexes: &'static [&'static str],
    pub patch_512k_hex: &'static str,
    pub patch_900k_hex: &'static str,
}

pub const CONTEXT_SIGNATURES: &[ContextSignature] = &[
    ContextSignature {
        id: "cli_main_256k_cap",
        desc: "CLI/Desktop GetCheckpointConfig 主路径 256K (0x3e800) cmovb 封顶",
        stock_hexes: &["8b54244c81fa00e80300be00e803000f42f289742450"],
        patch_512k_hex: "8b54244c81fa00d00700be00d007000f42f289742450",
        patch_900k_hex: "8b54244c81fa00e8030089d690909090909089742450",
    },
    ContextSignature {
        id: "cli_fallback_256k_cap",
        desc: "CLI/Desktop GetCheckpointConfig 兜底 256K (0x3e800) 赋值",
        stock_hexes: &["837a14007f07c7400c00e80300"],
        patch_512k_hex: "837a14007f07c7400c00d00700",
        patch_900k_hex: "837a14007f07c7400ca0bb0d00",
    },
    ContextSignature {
        id: "cli_serializer_max_ctx",
        desc: "CLI/Desktop populateContextWindowMetadata 前端上限显示值",
        stock_hexes: &[
            "4889442470488b8c24a80100008908b830000000",
            "4889442470488b8c24a00100008908b830000000",
        ],
        patch_512k_hex: "4889442470c70000d0070090909090b830000000",
        patch_900k_hex: "4889442470c70000000f0090909090b830000000",
    },
    ContextSignature {
        id: "ide_main_128k_cap",
        desc: "IDE GetCheckpointConfig 主路径 128K (0x1f400) cmovb 封顶",
        stock_hexes: &["8b4c245429d181f900f40100ba00f401000f42d18954244c"],
        patch_512k_hex: "8b4c245429d181f900d00700ba00d007000f42d18954244c",
        patch_900k_hex: "8b4c245429d181f900f4010089ca9090909090908954244c",
    },
];

/// 从二进制内置的 Mendel 实验配置快照 (snapshotmendelfp `model_profiles`) 解析出的原生默认上下文上限。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeCheckpointInfo {
    /// 主流模型默认 CASCADE_USE_EXPERIMENT_CHECKPOINTER 的 max_token_limit (如 512_000)
    pub primary_limit: u32,
    /// 使用 primary_limit 的模型配置组数
    pub primary_profile_count: usize,
    /// 包含 CASCADE_USE_EXPERIMENT_CHECKPOINTER 的模型配置组总数
    pub total_profiles: usize,
    /// base.checkpoint-variant 激活的高容量变体名 (如 "claude-1m_840k")
    pub variant_name: Option<String>,
    /// 该激活变体对应的 max_token_limit (如 840_000)
    pub variant_limit: Option<u32>,
}

pub fn format_token_cap_k(tokens: u32) -> String {
    if tokens >= 1_000_000 {
        if tokens % 1_000_000 == 0 {
            format!("{}M", tokens / 1_000_000)
        } else {
            format!("{:.1}M", tokens as f64 / 1_000_000.0)
        }
    } else if tokens >= 1_000 {
        format!("{}K", (tokens + 500) / 1_000)
    } else {
        tokens.to_string()
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct TemplateSlot {
    pub short_name: String,
    pub full_name: String,
    pub entry_offset: usize,
    pub data_offset: usize,
    pub data_length: usize,
    pub active_bytes: usize,
    pub is_stripped: bool,
    pub is_modified: bool,
    pub preview: String,
    pub content: String,
    /// 若存在 backup/*.bak 且能解析该槽位，保存官方原版文本，便于已修改状态下随时对照或复制原版
    pub stock_content: Option<String>,
}

impl TemplateSlot {
    /// 判断该槽位是否存在与当前生效文本不同的 `.bak` 原版内容。
    pub fn has_distinct_stock_backup(&self) -> bool {
        self.stock_content
            .as_deref()
            .is_some_and(|stock| stock != self.content)
    }

    /// 返回行内「一键复制」应使用的文本及是否为原版备份兜底 (`(text, is_stock_fallback)`)。
    pub fn preferred_copy_text(&self) -> Option<(&str, bool)> {
        if !self.content.is_empty() {
            Some((&self.content, false))
        } else if let Some(stock) = self.stock_content.as_deref().filter(|s| !s.is_empty()) {
            Some((stock, true))
        } else {
            None
        }
    }
}

/// 将指定内核的非空模板槽位拼接为带路径标题的纯文本，便于一键复制到剪贴板。
pub fn format_slots_bundle(slots: &[TemplateSlot], use_stock_backup: bool) -> String {
    let mut out = String::new();
    for s in slots {
        let text = if use_stock_backup {
            s.stock_content.as_deref().unwrap_or(s.content.as_str())
        } else {
            s.content.as_str()
        };
        if text.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&format!("=== {} ({} B) ===\n", s.short_name, text.len()));
        out.push_str(text);
    }
    out
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ContextGateHit {
    pub id: &'static str,
    pub desc: &'static str,
    pub mode: ContextMode,
    pub offset: usize,
}

const APPLY_EDITS_PREFIX_HEX: &str = "488b71104889742458488b711848897424384889d1";
const APPLY_EDITS_TAIL_STOCK_HEX: &str = "4883f8010f8474ffffff";
const APPLY_EDITS_TAIL_BYPASS_HEX: &str = "4883f801e975ffffff90";

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct BinaryInspection {
    pub id: String,
    pub label: String,
    pub path: PathBuf,
    pub exists: bool,
    pub bak_exists: bool,
    /// 存在 .bak 备份文件，但与当前二进制不属于同一官方版本（APP 更新后遗留）
    pub bak_stale: bool,
    /// 本次扫描检测到旧版 .bak 已过期且当前二进制为纯净官方版，已自动刷新 backup/*.bak
    pub bak_auto_refreshed: bool,
    pub file_size_mb: f64,
    pub modified_slot_count: usize,
    pub stripped_slot_count: usize,
    pub total_slot_capacity: usize,
    pub active_slot_bytes: usize,
    pub slots: Vec<TemplateSlot>,
    pub context_gates: Vec<ContextGateHit>,
    pub native_checkpoints: Option<NativeCheckpointInfo>,
    pub error: Option<String>,
}

impl BinaryInspection {
    pub fn effective_context_mode(&self) -> ContextMode {
        if self
            .context_gates
            .iter()
            .any(|g| g.mode == ContextMode::Unlock900K)
        {
            ContextMode::Unlock900K
        } else if self
            .context_gates
            .iter()
            .any(|g| g.mode == ContextMode::Unlock512K)
        {
            ContextMode::Unlock512K
        } else {
            ContextMode::Stock
        }
    }

    /// 检测该二进制在未打补丁时实际生效的默认上下文上限 (优先读取内置 `model_profiles`，其次回退旧版门禁签名)。
    pub fn native_default_tokens(&self) -> Option<u32> {
        if let Some(ref info) = self.native_checkpoints {
            if info.primary_limit > 0 {
                return Some(info.primary_limit);
            }
        }
        let has_cli_gate = self
            .context_gates
            .iter()
            .any(|g| g.id == "cli_main_256k_cap" || g.id == "cli_fallback_256k_cap");
        let has_ide_gate = self
            .context_gates
            .iter()
            .any(|g| g.id == "ide_main_128k_cap");
        if has_ide_gate && !has_cli_gate {
            Some(128_000)
        } else if has_cli_gate {
            Some(256_000)
        } else {
            None
        }
    }

    pub fn has_native_512k(&self) -> bool {
        self.native_default_tokens()
            .is_some_and(|t| t >= 512_000)
    }

    pub fn context_status_short(&self) -> String {
        match self.effective_context_mode() {
            ContextMode::Unlock900K => "900K/1M 已解锁".to_string(),
            ContextMode::Unlock512K => "512K 已解锁".to_string(),
            ContextMode::Stock => match self.native_default_tokens() {
                Some(cap) if cap >= 512_000 => format!("{} 原生默认", format_token_cap_k(cap)),
                Some(cap) => format!("{} 默认", format_token_cap_k(cap)),
                None => "官方默认".to_string(),
            },
        }
    }

    pub fn context_status_detail(&self) -> String {
        let mut lines = Vec::new();
        if let Some(ref info) = self.native_checkpoints {
            let mut s = format!(
                "内置 model_profiles 主流模型默认 {} ({} token，共 {}/{} 组)",
                format_token_cap_k(info.primary_limit),
                info.primary_limit,
                info.primary_profile_count,
                info.total_profiles
            );
            if let (Some(ref vname), Some(vlim)) = (&info.variant_name, info.variant_limit) {
                s.push_str(&format!(
                    "；激活变体 {} 为 {} ({} token)",
                    vname,
                    format_token_cap_k(vlim),
                    vlim
                ));
            }
            lines.push(s);
        }
        match self.effective_context_mode() {
            ContextMode::Stock if self.has_native_512k() => {
                lines.push(
                    "旧版 GetCheckpointConfig 256K 门禁仅作用于无 model_profiles 覆盖的兜底路径。"
                        .to_string(),
                );
            }
            ContextMode::Stock => {
                if let Some(cap) = self.native_default_tokens() {
                    lines.push(format!(
                        "检测到旧版内核默认门禁上限 {} ({} token)。",
                        format_token_cap_k(cap),
                        cap
                    ));
                } else {
                    lines.push("未命中旧版 256K/128K 门禁补丁，当前为官方默认状态。".to_string());
                }
            }
            ContextMode::Unlock512K => {
                lines.push("已对旧版二进制门禁写入 512K (512,000) 补丁。".to_string());
            }
            ContextMode::Unlock900K => {
                lines.push("已对旧版二进制门禁写入 900K / 1M (983,040) 补丁。".to_string());
            }
        }
        lines.join("\n")
    }

    pub fn is_prompt_stock(&self) -> bool {
        self.modified_slot_count == 0
    }

    pub fn prompt_status_label(&self, matched_preset_name: Option<&str>) -> String {
        if self.modified_slot_count == 0 {
            "官方原版 (未修改)".to_string()
        } else if let Some(name) = matched_preset_name {
            name.to_string()
        } else {
            format!(
                "自定义修改 ({} 项变更 / {} 项清空)",
                self.modified_slot_count, self.stripped_slot_count
            )
        }
    }

    pub fn prompt_status_short(&self, matched_preset_name: Option<&str>) -> String {
        if self.modified_slot_count == 0 {
            "官方原版".to_string()
        } else if let Some(name) = matched_preset_name {
            name.to_string()
        } else {
            format!("自定义 ({}项已改)", self.modified_slot_count)
        }
    }
}

pub fn local_appdata_dir() -> PathBuf {
    if let Ok(p) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(p);
    }
    if let Ok(home) = std::env::var("USERPROFILE") {
        return PathBuf::from(home).join("AppData").join("Local");
    }
    PathBuf::from("C:/Users/Administrator/AppData/Local")
}

pub fn user_home_dir() -> PathBuf {
    if let Ok(home) = std::env::var("USERPROFILE") {
        return PathBuf::from(home);
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home);
    }
    PathBuf::from("C:/Users/Administrator")
}

pub fn app_backup_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("backup")))
        .unwrap_or_else(|| PathBuf::from("backup"))
}

pub fn binary_backup_path(id: &str, target_path: &Path) -> PathBuf {
    let fname = target_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let bak_name = if id == "ide_hub" {
        format!("ide_hub_{}.bak", fname)
    } else {
        format!("{}.bak", fname)
    };
    app_backup_dir().join(bak_name)
}

fn candidate_binary_baks(id: &str, target_path: &Path) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(2);
    let primary = binary_backup_path(id, target_path);
    if primary.exists() {
        out.push(primary);
    }
    let legacy = PathBuf::from(format!("{}.bak", target_path.display()));
    if legacy.exists() && !out.iter().any(|p| p == &legacy) {
        out.push(legacy);
    }
    out
}

fn resolve_standalone_agy_path() -> PathBuf {
    let default_path = local_appdata_dir().join("agy").join("bin").join("agy.exe");
    if default_path.exists() {
        return default_path;
    }
    if let Ok(out) = Command::new("where.exe")
        .arg("agy.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let p = PathBuf::from(line.trim());
                if p.exists() {
                    return p;
                }
            }
        }
    }
    default_path
}

pub fn target_binaries() -> Vec<(String, String, PathBuf)> {
    let local = local_appdata_dir();
    let home = user_home_dir();

    let desktop_path = local
        .join("Programs")
        .join("antigravity")
        .join("resources")
        .join("bin")
        .join("language_server.exe");

    let standalone_path = resolve_standalone_agy_path();

    let ide_legacy_path = local
        .join("Programs")
        .join("Antigravity IDE")
        .join("resources")
        .join("app")
        .join("extensions")
        .join("antigravity")
        .join("bin")
        .join("language_server_windows_x64.exe");

    let ide_hub_path = home.join(".gemini").join("bin").join("agy.exe");

    let mut list = vec![
        (
            "cli".to_string(),
            "桌面端内核 (language_server.exe)".to_string(),
            desktop_path,
        ),
        (
            "standalone".to_string(),
            "独立版 CLI (agy.exe)".to_string(),
            standalone_path.clone(),
        ),
    ];

    if ide_legacy_path.exists() || !ide_hub_path.exists() {
        list.push((
            "ide".to_string(),
            "IDE 插件内核 (language_server_windows_x64.exe)".to_string(),
            ide_legacy_path.clone(),
        ));
    }
    if ide_hub_path.exists() && ide_hub_path != standalone_path {
        list.push((
            "ide_hub".to_string(),
            "IDE 2.6+ 后端 (~/.gemini/bin/agy.exe)".to_string(),
            ide_hub_path,
        ));
    }

    list
}

// ============================================================================
// PE64 + Go embed.FS 解析器
// ============================================================================

#[derive(Debug, Clone, Copy)]
struct PeSection {
    v_size: u32,
    v_addr: u32,
    raw_size: u32,
    raw_ptr: u32,
}

fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    buf.get(off..off + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    buf.get(off..off + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64_le(buf: &[u8], off: usize) -> Option<u64> {
    buf.get(off..off + 8).map(|s| {
        u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    find_subslice_from(haystack, needle, 0)
}

fn find_subslice_from(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    if needle.is_empty() || start >= haystack.len() || needle.len() > haystack.len() - start {
        return None;
    }
    let first = needle[0];
    let last_valid = haystack.len() - needle.len();
    let mut pos = start;
    while pos <= last_valid {
        let rel = haystack[pos..=last_valid]
            .iter()
            .position(|&b| b == first)?;
        let idx = pos + rel;
        if &haystack[idx..idx + needle.len()] == needle {
            return Some(idx);
        }
        pos = idx + 1;
    }
    None
}

fn extract_balanced_json_object(buf: &[u8], start: usize, max_bytes: usize) -> Option<&[u8]> {
    if buf.get(start) != Some(&b'{') {
        return None;
    }
    let end_limit = start.saturating_add(max_bytes).min(buf.len());
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, &b) in buf[start..end_limit].iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else {
            match b {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(&buf[start..=start + offset]);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

fn extract_json_string_field(slice: &[u8], field_key: &[u8]) -> Option<String> {
    let mut search_from = 0usize;
    let mut last_match = None;
    while let Some(pos) = find_subslice_from(slice, field_key, search_from) {
        let mut p = pos + field_key.len();
        while p < slice.len() && slice[p].is_ascii_whitespace() {
            p += 1;
        }
        if slice.get(p) == Some(&b':') {
            p += 1;
            while p < slice.len() && slice[p].is_ascii_whitespace() {
                p += 1;
            }
            if slice.get(p) == Some(&b'"') {
                let str_start = p;
                p += 1;
                let mut escaped = false;
                while p < slice.len() {
                    let b = slice[p];
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        if let Ok(val) = serde_json::from_slice::<String>(&slice[str_start..=p]) {
                            if !val.is_empty() {
                                last_match = Some(val);
                            }
                        }
                        break;
                    }
                    p += 1;
                }
            }
        }
        search_from = pos + field_key.len();
    }
    last_match
}

fn extract_max_token_limit(raw: &serde_json::Value) -> Option<u32> {
    let parsed_owned;
    let obj = if let Some(s) = raw.as_str() {
        parsed_owned = serde_json::from_str::<serde_json::Value>(s).ok()?;
        parsed_owned.as_object()?
    } else {
        raw.as_object()?
    };
    let lim = obj.get("max_token_limit")?;
    if let Some(n) = lim.as_u64() {
        u32::try_from(n).ok().filter(|&v| v > 0)
    } else if let Some(s) = lim.as_str() {
        s.trim().parse::<u32>().ok().filter(|&v| v > 0)
    } else {
        None
    }
}

/// 扫描二进制内嵌的 Mendel 快照 JSON (`model_profiles`)，提取各模型原生默认 `max_token_limit`。
pub fn inspect_native_checkpoint_profiles(buf: &[u8]) -> Option<NativeCheckpointInfo> {
    const NEEDLE: &[u8] = b"\"model_profiles\"";
    let mut search_from = 0usize;
    while let Some(key_pos) = find_subslice_from(buf, NEEDLE, search_from) {
        search_from = key_pos + NEEDLE.len();
        let mut p = search_from;
        while p < buf.len() && buf[p].is_ascii_whitespace() {
            p += 1;
        }
        if buf.get(p) != Some(&b':') {
            continue;
        }
        p += 1;
        while p < buf.len() && buf[p].is_ascii_whitespace() {
            p += 1;
        }
        if buf.get(p) != Some(&b'{') {
            continue;
        }
        let Some(obj_slice) = extract_balanced_json_object(buf, p, 512 * 1024) else {
            continue;
        };
        let Ok(serde_json::Value::Object(profiles)) =
            serde_json::from_slice::<serde_json::Value>(obj_slice)
        else {
            continue;
        };

        let prefix_start = key_pos.saturating_sub(128 * 1024);
        let variant_name =
            extract_json_string_field(&buf[prefix_start..key_pos], b"\"checkpoint-variant\"");
        let variant_key = variant_name
            .as_ref()
            .map(|v| format!("CASCADE_USE_EXPERIMENT_CHECKPOINTER/{}", v));

        let mut standard_limits = Vec::new();
        let mut variant_limit: Option<u32> = None;

        for profile_val in profiles.values() {
            let Some(profile_obj) = profile_val.as_object() else {
                continue;
            };
            if let Some(raw_ckpt) = profile_obj.get("CASCADE_USE_EXPERIMENT_CHECKPOINTER") {
                if let Some(lim) = extract_max_token_limit(raw_ckpt) {
                    standard_limits.push(lim);
                }
            }
            if let Some(ref vk) = variant_key {
                if let Some(raw_var) = profile_obj.get(vk) {
                    if let Some(lim) = extract_max_token_limit(raw_var) {
                        variant_limit = Some(variant_limit.map_or(lim, |cur| cur.max(lim)));
                    }
                }
            }
        }

        if let Some(&primary_limit) = standard_limits.iter().max() {
            let primary_profile_count = standard_limits
                .iter()
                .filter(|&&v| v == primary_limit)
                .count();
            return Some(NativeCheckpointInfo {
                primary_limit,
                primary_profile_count,
                total_profiles: standard_limits.len(),
                variant_name: if variant_limit.is_some() {
                    variant_name
                } else {
                    None
                },
                variant_limit,
            });
        }
    }
    None
}

pub fn compute_active_bytes(raw_text: &str) -> (usize, bool) {
    // 兼容读取历史版本写入的 {{- /* ... */ -}} 与当前统一使用的不吞换行注释 {{/* ... */}}
    if raw_text.ends_with("*/}}") {
        if let Some(idx) = raw_text.rfind("{{/*") {
            if idx + 8 <= raw_text.len() && raw_text[idx + 4..raw_text.len() - 4].bytes().all(|b| b == b' ') {
                return (idx, idx == 0);
            }
        }
    }
    if raw_text.ends_with("*/ -}}") {
        if let Some(idx) = raw_text.rfind("{{- /*") {
            if idx + 12 <= raw_text.len() && raw_text[idx + 6..raw_text.len() - 6].bytes().all(|b| b == b' ') {
                return (idx, idx == 0);
            }
        }
    }
    (raw_text.len(), false)
}

pub fn parse_pe_embed_templates(buf: &[u8]) -> Result<BTreeMap<String, TemplateSlot>, String> {
    let pe_offset = read_u32_le(buf, 0x3c).ok_or("Invalid PE header offset")? as usize;
    let num_sections = read_u16_le(buf, pe_offset + 6).ok_or("Invalid PE num_sections")? as usize;
    let opt_hdr_size = read_u16_le(buf, pe_offset + 20).ok_or("Invalid PE opt_hdr_size")? as usize;
    let image_base = read_u64_le(buf, pe_offset + 24 + 24).ok_or("Invalid PE image_base")?;
    let sec_table_off = pe_offset + 24 + opt_hdr_size;

    let mut sections = Vec::with_capacity(num_sections);
    for i in 0..num_sections {
        let off = sec_table_off + i * 40;
        let v_size = read_u32_le(buf, off + 8).ok_or("Section v_size OOB")?;
        let v_addr = read_u32_le(buf, off + 12).ok_or("Section v_addr OOB")?;
        let raw_size = read_u32_le(buf, off + 16).ok_or("Section raw_size OOB")?;
        let raw_ptr = read_u32_le(buf, off + 20).ok_or("Section raw_ptr OOB")?;
        sections.push(PeSection {
            v_size,
            v_addr,
            raw_size,
            raw_ptr,
        });
    }

    let file_offset_to_va = |foff: usize| -> Option<u64> {
        let f = foff as u32;
        for s in &sections {
            if f >= s.raw_ptr && f < s.raw_ptr.saturating_add(s.raw_size) {
                return Some(image_base + (s.v_addr + (f - s.raw_ptr)) as u64);
            }
        }
        None
    };

    let va_to_file_offset = |va: u64| -> Option<usize> {
        if va < image_base {
            return None;
        }
        let rva = (va - image_base) as u32;
        for s in &sections {
            if rva >= s.v_addr && rva < s.v_addr.saturating_add(s.v_size) {
                return Some((s.raw_ptr + (rva - s.v_addr)) as usize);
            }
        }
        None
    };

    let anchor_name =
        b"google3/third_party/jetski/prompt/template_provider/templates/system_prompts/identity.tmpl";
    let foff = find_subslice(buf, anchor_name)
        .ok_or_else(|| "Cannot find identity.tmpl path string in binary".to_string())?;
    let va = file_offset_to_va(foff).ok_or("Cannot map identity.tmpl file offset to VA")?;

    let mut needle = [0u8; 16];
    needle[0..8].copy_from_slice(&va.to_le_bytes());
    needle[8..16].copy_from_slice(&(anchor_name.len() as u64).to_le_bytes());

    let entry_off = find_subslice(buf, &needle)
        .ok_or_else(|| "Cannot locate Go embed.FS slice entry for identity.tmpl".to_string())?;

    let prefix = "google3/third_party/jetski/prompt/template_provider/templates/";
    let sys_prefix =
        "google3/third_party/jetski/prompt/template_provider/templates/system_prompts/";
    let mut templates = BTreeMap::new();

    for k in -12isize..=12isize {
        let e_signed = entry_off as isize + k * 48;
        if e_signed < 0 {
            continue;
        }
        let e = e_signed as usize;
        if e + 48 > buf.len() {
            continue;
        }
        let n_va = match read_u64_le(buf, e) {
            Some(v) => v,
            None => continue,
        };
        let n_len = match read_u64_le(buf, e + 8) {
            Some(v) => v as usize,
            None => continue,
        };
        let d_va = match read_u64_le(buf, e + 16) {
            Some(v) => v,
            None => continue,
        };
        let d_len = match read_u64_le(buf, e + 24) {
            Some(v) => v as usize,
            None => continue,
        };

        if n_len == 0 || n_len >= 240 {
            continue;
        }
        let n_off = match va_to_file_offset(n_va) {
            Some(o) if o + n_len <= buf.len() => o,
            _ => continue,
        };
        let d_off = match va_to_file_offset(d_va) {
            Some(o) if o + d_len <= buf.len() => o,
            _ => continue,
        };

        let full_name = match std::str::from_utf8(&buf[n_off..n_off + n_len]) {
            Ok(s) => s.to_string(),
            Err(_) => continue,
        };
        if !full_name.starts_with(sys_prefix) {
            continue;
        }
        let short_name = full_name.trim_start_matches(prefix).to_string();
        let raw_str = String::from_utf8_lossy(&buf[d_off..d_off + d_len]);
        let (active_bytes, is_stripped) = compute_active_bytes(&raw_str);
        let is_modified = active_bytes != d_len;
        let content = raw_str
            .get(..active_bytes.min(raw_str.len()))
            .unwrap_or(&raw_str)
            .to_string();
        let preview_slice: String = content.chars().take(140).collect();

        templates.insert(
            short_name.clone(),
            TemplateSlot {
                short_name,
                full_name,
                entry_offset: e,
                data_offset: d_off,
                data_length: d_len,
                active_bytes,
                is_stripped,
                is_modified,
                preview: if is_stripped {
                    "[STRIPPED 0B — {{- /* ... */ -}}]".to_string()
                } else {
                    preview_slice.replace('\n', " ")
                },
                content,
                stock_content: None,
            },
        );
    }

    if templates.is_empty() {
        return Err("No embed.FS prompt templates parsed".to_string());
    }
    Ok(templates)
}

pub fn write_padded_template(
    buf: &mut [u8],
    slot: &TemplateSlot,
    new_text: &str,
) -> Result<usize, String> {
    let encoded = new_text.as_bytes();
    if encoded.len() > slot.data_length {
        return Err(format!(
            "模板 {} 超出上限: 当前 {}B > 上限 {}B (超出 {}B)",
            display_slot_name(&slot.short_name),
            encoded.len(),
            slot.data_length,
            encoded.len() - slot.data_length
        ));
    }
    let pad_len = slot.data_length - encoded.len();
    // 统一使用不带连字符的 {{/*   */}}，避免吃掉用户正文末尾换行符
    let padding = if pad_len >= 8 {
        let mut s = String::with_capacity(pad_len);
        s.push_str("{{/*");
        s.push_str(&" ".repeat(pad_len - 8));
        s.push_str("*/}}");
        s.into_bytes()
    } else {
        vec![b' '; pad_len]
    };

    let start = slot.data_offset;
    buf[start..start + encoded.len()].copy_from_slice(encoded);
    buf[start + encoded.len()..start + slot.data_length].copy_from_slice(&padding);
    Ok(encoded.len())
}

pub fn inspect_context_state(buf: &[u8]) -> Vec<ContextGateHit> {
    let mut results = Vec::new();
    for sig in CONTEXT_SIGNATURES {
        let b_512 = hex::decode(sig.patch_512k_hex).unwrap_or_default();
        let b_900 = hex::decode(sig.patch_900k_hex).unwrap_or_default();

        let stock_hit = sig.stock_hexes.iter().find_map(|sh| {
            let b_stock = hex::decode(sh).unwrap_or_default();
            find_subslice(buf, &b_stock)
        });

        if let Some(off) = stock_hit {
            results.push(ContextGateHit {
                id: sig.id,
                desc: sig.desc,
                mode: ContextMode::Stock,
                offset: off,
            });
        } else if let Some(off) = find_subslice(buf, &b_512) {
            results.push(ContextGateHit {
                id: sig.id,
                desc: sig.desc,
                mode: ContextMode::Unlock512K,
                offset: off,
            });
        } else if let Some(off) = find_subslice(buf, &b_900) {
            results.push(ContextGateHit {
                id: sig.id,
                desc: sig.desc,
                mode: ContextMode::Unlock900K,
                offset: off,
            });
        }
    }
    results
}

pub fn inspect_all_binaries() -> Vec<BinaryInspection> {
    let targets = target_binaries();
    std::thread::scope(|s| {
        let handles: Vec<_> = targets
            .into_iter()
            .map(|(id, label, path)| s.spawn(move || inspect_single_binary(id, label, path)))
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .collect()
    })
}

fn pe_headers_slice(buf: &[u8]) -> Option<&[u8]> {
    let pe_offset = read_u32_le(buf, 0x3c)? as usize;
    if buf.get(pe_offset..pe_offset + 4) != Some(b"PE\0\0") {
        return None;
    }
    let num_sections = read_u16_le(buf, pe_offset + 6)? as usize;
    let opt_hdr_size = read_u16_le(buf, pe_offset + 20)? as usize;
    let sec_table_end = pe_offset
        .checked_add(24)?
        .checked_add(opt_hdr_size)?
        .checked_add(num_sections.checked_mul(40)?)?;
    let size_of_headers = read_u32_le(buf, pe_offset + 24 + 60)? as usize;
    let header_end = size_of_headers.max(sec_table_end);
    if header_end == 0 || header_end > buf.len() {
        return None;
    }
    Some(&buf[..header_end])
}

/// 判断备份二进制与当前二进制是否源自同一官方版本（允许当前二进制带有等长原位补丁）。
pub fn is_backup_compatible_with_binary(
    cur_buf: &[u8],
    cur_templates: &BTreeMap<String, TemplateSlot>,
    bak_buf: &[u8],
    bak_templates: &BTreeMap<String, TemplateSlot>,
) -> bool {
    if cur_buf.len() != bak_buf.len() {
        return false;
    }
    match (pe_headers_slice(cur_buf), pe_headers_slice(bak_buf)) {
        (Some(cur_hdr), Some(bak_hdr)) if cur_hdr == bak_hdr => {}
        _ => return false,
    }
    if cur_templates.is_empty() || cur_templates.len() != bak_templates.len() {
        return false;
    }
    cur_templates.iter().all(|(name, cur_slot)| {
        bak_templates.get(name).is_some_and(|bak_slot| {
            cur_slot.entry_offset == bak_slot.entry_offset
                && cur_slot.data_offset == bak_slot.data_offset
                && cur_slot.data_length == bak_slot.data_length
        })
    })
}

fn has_apply_edits_bypass(buf: &[u8]) -> bool {
    let prefix = hex::decode(APPLY_EDITS_PREFIX_HEX).unwrap_or_default();
    let tail_bypass = hex::decode(APPLY_EDITS_TAIL_BYPASS_HEX).unwrap_or_default();
    let Some(prefix_off) = find_subslice(buf, &prefix) else {
        return false;
    };
    let tail_off = prefix_off + prefix.len() + 5;
    tail_off + tail_bypass.len() <= buf.len()
        && &buf[tail_off..tail_off + tail_bypass.len()] == tail_bypass.as_slice()
}

/// 检测目标二进制是否不含已知补丁痕迹（无模板填充注释、无上下文门禁补丁、无 applyEdits 绕过）。
pub fn is_binary_apparently_stock(
    buf: &[u8],
    templates: &BTreeMap<String, TemplateSlot>,
) -> bool {
    let any_slot_padded = templates.values().any(|s| s.is_modified || s.is_stripped);
    let any_ctx_patched = inspect_context_state(buf)
        .iter()
        .any(|g| g.mode != ContextMode::Stock);
    !any_slot_padded && !any_ctx_patched && !has_apply_edits_bypass(buf)
}

pub(crate) fn write_backup_file(bak_path: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = bak_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建备份目录失败 ({}): {}", parent.display(), e))?;
    }
    let tmp_path = PathBuf::from(format!("{}.tmp", bak_path.display()));
    fs::write(&tmp_path, data)
        .map_err(|e| format!("写入临时备份失败 ({}): {}", tmp_path.display(), e))?;
    if bak_path.exists() {
        let _ = fs::remove_file(bak_path);
    }
    if let Err(e) = fs::rename(&tmp_path, bak_path) {
        let _ = fs::remove_file(&tmp_path);
        fs::write(bak_path, data)
            .map_err(|e2| format!("更新备份失败 ({}): {} / {}", bak_path.display(), e, e2))?;
    }
    Ok(())
}

fn ensure_compatible_binary_backup(
    cur_buf: &[u8],
    bak_path: &Path,
    legacy_bak_path: &Path,
    logs: &mut Vec<String>,
) -> Result<Vec<u8>, String> {
    let cur_templates = parse_pe_embed_templates(cur_buf)?;

    let mut stale_primary_found = false;
    if bak_path.exists() {
        if let Ok(bak_buf) = fs::read(bak_path) {
            if let Ok(bak_templates) = parse_pe_embed_templates(&bak_buf) {
                if is_backup_compatible_with_binary(
                    cur_buf,
                    &cur_templates,
                    &bak_buf,
                    &bak_templates,
                ) {
                    return Ok(bak_buf);
                }
            }
        }
        stale_primary_found = true;
    }

    if legacy_bak_path.exists() && legacy_bak_path != bak_path {
        if let Ok(legacy_buf) = fs::read(legacy_bak_path) {
            if let Ok(legacy_templates) = parse_pe_embed_templates(&legacy_buf) {
                if is_backup_compatible_with_binary(
                    cur_buf,
                    &cur_templates,
                    &legacy_buf,
                    &legacy_templates,
                ) && is_binary_apparently_stock(&legacy_buf, &legacy_templates)
                {
                    write_backup_file(bak_path, &legacy_buf)?;
                    logs.push(format!(
                        "  [BACKUP] 已迁移同版本原始备份: {}",
                        bak_path.display()
                    ));
                    return Ok(legacy_buf);
                }
            }
        }
    }

    if !is_binary_apparently_stock(cur_buf, &cur_templates) {
        return Err(format!(
            "检测到当前内核带有已修改补丁，但备份 {} {}；为避免跨版本偏移错位损坏程序，已中止写入。请先恢复或重装官方客户端后再操作。",
            bak_path.display(),
            if stale_primary_found {
                "属于旧版本（已过期）"
            } else {
                "不存在"
            }
        ));
    }

    write_backup_file(bak_path, cur_buf)?;
    if stale_primary_found {
        logs.push(format!(
            "  [BACKUP] 检测到内核已更新，旧备份已过期，已自动刷新为当前新版基准备份: {}",
            bak_path.display()
        ));
    } else {
        logs.push(format!("  [BACKUP] 已创建原始备份: {}", bak_path.display()));
    }
    Ok(cur_buf.to_vec())
}

fn inspect_binary_buffer(
    id: String,
    label: String,
    path: PathBuf,
    buf: &[u8],
    candidate_baks: &[Vec<u8>],
) -> BinaryInspection {
    let file_size_mb = buf.len() as f64 / (1024.0 * 1024.0);
    let bak_exists = !candidate_baks.is_empty();

    match parse_pe_embed_templates(buf) {
        Ok(mut templates) => {
            let compatible_bak = candidate_baks.iter().find_map(|bak_buf| {
                let bak_map = parse_pe_embed_templates(bak_buf).ok()?;
                is_backup_compatible_with_binary(buf, &templates, bak_buf, &bak_map)
                    .then_some((bak_buf.as_slice(), bak_map))
            });
            let bak_stale = bak_exists && compatible_bak.is_none();

            if let Some((bak_buf, bak_map)) = compatible_bak {
                for (name, slot) in templates.iter_mut() {
                    if let Some(bak_slot) = bak_map.get(name) {
                        let cur_end = (slot.data_offset + slot.data_length).min(buf.len());
                        let bak_end =
                            (bak_slot.data_offset + bak_slot.data_length).min(bak_buf.len());
                        slot.is_modified = buf[slot.data_offset..cur_end]
                            != bak_buf[bak_slot.data_offset..bak_end];
                        slot.stock_content = Some(bak_slot.content.clone());
                    }
                }
            }

            let context_gates = inspect_context_state(buf);
            let native_checkpoints = inspect_native_checkpoint_profiles(buf);
            let slots: Vec<TemplateSlot> = templates.into_values().collect();
            let total_slot_capacity: usize = slots.iter().map(|s| s.data_length).sum();
            let active_slot_bytes: usize = slots.iter().map(|s| s.active_bytes).sum();
            let modified_slot_count = slots.iter().filter(|s| s.is_modified).count();
            let stripped_slot_count = slots.iter().filter(|s| s.is_stripped).count();

            BinaryInspection {
                id,
                label,
                path,
                exists: true,
                bak_exists,
                bak_stale,
                bak_auto_refreshed: false,
                file_size_mb,
                modified_slot_count,
                stripped_slot_count,
                total_slot_capacity,
                active_slot_bytes,
                slots,
                context_gates,
                native_checkpoints,
                error: None,
            }
        }
        Err(e) => BinaryInspection {
            id,
            label,
            path,
            exists: true,
            bak_exists,
            bak_stale: false,
            bak_auto_refreshed: false,
            file_size_mb,
            modified_slot_count: 0,
            stripped_slot_count: 0,
            total_slot_capacity: 0,
            active_slot_bytes: 0,
            slots: Vec::new(),
            context_gates: Vec::new(),
            native_checkpoints: None,
            error: Some(e),
        },
    }
}

/// 若 backup/ 下的主备份已过期且当前内核为官方纯净新版，自动用当前新版刷新该备份。
fn refresh_stale_binary_backup_if_needed(
    cur_buf: &[u8],
    primary_bak: &Path,
    res: &mut BinaryInspection,
) -> bool {
    if !res.bak_stale || !primary_bak.exists() || res.error.is_some() {
        return false;
    }
    let Ok(cur_templates) = parse_pe_embed_templates(cur_buf) else {
        return false;
    };
    if !is_binary_apparently_stock(cur_buf, &cur_templates) {
        return false;
    }
    if write_backup_file(primary_bak, cur_buf).is_ok() {
        res.bak_exists = true;
        res.bak_stale = false;
        res.bak_auto_refreshed = true;
        for slot in &mut res.slots {
            slot.stock_content = Some(slot.content.clone());
        }
        return true;
    }
    false
}

fn inspect_single_binary(id: String, label: String, path: PathBuf) -> BinaryInspection {
    let exists = path.exists();
    let primary_bak = binary_backup_path(&id, &path);
    let bak_paths = candidate_binary_baks(&id, &path);
    let bak_exists = !bak_paths.is_empty();

    if !exists {
        return BinaryInspection {
            id,
            label,
            path,
            exists: false,
            bak_exists,
            bak_stale: false,
            bak_auto_refreshed: false,
            file_size_mb: 0.0,
            modified_slot_count: 0,
            stripped_slot_count: 0,
            total_slot_capacity: 0,
            active_slot_bytes: 0,
            slots: Vec::new(),
            context_gates: Vec::new(),
            native_checkpoints: None,
            error: None,
        };
    }

    match fs::read(&path) {
        Ok(buf) => {
            let candidate_baks: Vec<Vec<u8>> = bak_paths
                .iter()
                .filter_map(|p| fs::read(p).ok())
                .collect();
            let mut res = inspect_binary_buffer(id, label, path, &buf, &candidate_baks);
            res.bak_exists = bak_exists;
            if bak_exists && candidate_baks.is_empty() {
                res.bak_stale = true;
            }
            refresh_stale_binary_backup_if_needed(&buf, &primary_bak, &mut res);
            res
        }
        Err(e) => BinaryInspection {
            id,
            label,
            path,
            exists: true,
            bak_exists,
            bak_stale: false,
            bak_auto_refreshed: false,
            file_size_mb: 0.0,
            modified_slot_count: 0,
            stripped_slot_count: 0,
            total_slot_capacity: 0,
            active_slot_bytes: 0,
            slots: Vec::new(),
            context_gates: Vec::new(),
            native_checkpoints: None,
            error: Some(format!("读取失败: {}", e)),
        },
    }
}

pub fn apply_prompt_patch_to_buffer(
    buf: &mut [u8],
    bak_buf: &[u8],
    patch: &PromptPatch,
) -> Result<String, String> {
    let bak_templates = parse_pe_embed_templates(bak_buf)?;
    let cur_templates = parse_pe_embed_templates(buf)?;
    if !is_backup_compatible_with_binary(buf, &cur_templates, bak_buf, &bak_templates) {
        return Err(
            "备份文件 (backup/*.bak) 与当前内核版本不一致，已中止提示词补丁写入以防损坏程序"
                .to_string(),
        );
    }

    // 预先校验各目标槽位字节上限
    let mut ops: Vec<(String, &String)> = Vec::with_capacity(patch.slots.len());
    for (raw_key, text) in &patch.slots {
        let key = normalize_slot_key(raw_key);
        let Some(cur_slot) = cur_templates.get(&key) else {
            continue;
        };
        if text.len() > cur_slot.data_length {
            return Err(format!(
                "模板 {} 超出上限: 当前 {}B > 上限 {}B (超出 {}B)",
                display_slot_name(&key),
                text.len(),
                cur_slot.data_length,
                text.len() - cur_slot.data_length
            ));
        }
        ops.push((key, text));
    }

    // Step 1: 先从 .bak 完整还原模板槽位，保证任意预设切换 100% 干净无损
    for (key, cur_slot) in &cur_templates {
        if let Some(bak_slot) = bak_templates.get(key) {
            if cur_slot.data_length == bak_slot.data_length && cur_slot.data_length > 0 {
                buf[cur_slot.data_offset..cur_slot.data_offset + cur_slot.data_length]
                    .copy_from_slice(
                        &bak_buf[bak_slot.data_offset..bak_slot.data_offset + bak_slot.data_length],
                    );
            }
        }
    }

    let mut replaced_count = 0usize;
    let mut stripped_count = 0usize;
    for (key, text) in &ops {
        let cur_slot = &cur_templates[key];
        write_padded_template(buf, cur_slot, text)?;
        if text.is_empty() {
            stripped_count += 1;
        } else {
            replaced_count += 1;
        }
    }

    let is_stock = ops.is_empty();

    // 处理 CLI v2.29+ genericsystemprompt.applyEdits 的启动模板子串强校验 (防止 code=2 panic)
    // 原版特征: mov rsi,[rcx+10h]; mov [rsp+58h],rsi; mov rsi,[rcx+18h]; mov [rsp+38h],rsi; mov rcx,rdx; call strings.Count; cmp rax,1; je -0x8c
    let apply_edits_prefix = hex::decode(APPLY_EDITS_PREFIX_HEX).unwrap_or_default();
    let apply_edits_tail_stock = hex::decode(APPLY_EDITS_TAIL_STOCK_HEX).unwrap_or_default();
    let apply_edits_tail_bypass = hex::decode(APPLY_EDITS_TAIL_BYPASS_HEX).unwrap_or_default();

    if let Some(prefix_off) = find_subslice(bak_buf, &apply_edits_prefix) {
        let tail_off = prefix_off + apply_edits_prefix.len() + 5; // 跳过 5 字节 call strings.Count
        if tail_off + 10 <= bak_buf.len()
            && tail_off + 10 <= buf.len()
            && &bak_buf[tail_off..tail_off + 10] == apply_edits_tail_stock.as_slice()
            && &buf[prefix_off..prefix_off + apply_edits_prefix.len()]
                == apply_edits_prefix.as_slice()
            && (&buf[tail_off..tail_off + 10] == apply_edits_tail_stock.as_slice()
                || &buf[tail_off..tail_off + 10] == apply_edits_tail_bypass.as_slice())
        {
            if is_stock {
                buf[tail_off..tail_off + 10].copy_from_slice(&apply_edits_tail_stock);
            } else {
                buf[tail_off..tail_off + 10].copy_from_slice(&apply_edits_tail_bypass);
            }
        }
    }

    if is_stock {
        Ok(format!(
            "已将全部 {} 个 .tmpl 槽位还原为 100% 官方原版",
            cur_templates.len()
        ))
    } else {
        Ok(format!(
            "已应用预设 [{}]: 清空 {} 槽, 改写 {} 槽",
            patch.name, stripped_count, replaced_count
        ))
    }
}

pub fn apply_context_patch_to_buffer(
    buf: &mut [u8],
    bak_buf: &[u8],
    mode: ContextMode,
) -> Result<Vec<String>, String> {
    if buf.len() != bak_buf.len() {
        return Err(format!(
            "备份文件与当前内核大小不一致 ({}B != {}B)，已中止上下文补丁写入以防偏移错位",
            bak_buf.len(),
            buf.len()
        ));
    }
    if buf.starts_with(b"MZ") || bak_buf.starts_with(b"MZ") {
        match (pe_headers_slice(buf), pe_headers_slice(bak_buf)) {
            (Some(cur_hdr), Some(bak_hdr)) if cur_hdr == bak_hdr => {}
            _ => {
                return Err(
                    "备份文件 (backup/*.bak) 与当前内核 PE 头不一致，已中止上下文补丁写入以防损坏程序"
                        .to_string(),
                );
            }
        }
    }

    let mut pending: Vec<(&'static str, usize, Vec<u8>)> = Vec::new();
    for sig in CONTEXT_SIGNATURES {
        let mut matched_stock: Option<(usize, Vec<u8>)> = None;
        for sh in sig.stock_hexes {
            let b_stock = hex::decode(sh).map_err(|e| e.to_string())?;
            if let Some(off) = find_subslice(bak_buf, &b_stock) {
                matched_stock = Some((off, b_stock));
                break;
            }
        }
        let Some((off_in_bak, b_stock)) = matched_stock else {
            continue;
        };
        let b_512 = hex::decode(sig.patch_512k_hex).map_err(|e| e.to_string())?;
        let b_900 = hex::decode(sig.patch_900k_hex).map_err(|e| e.to_string())?;
        let end = off_in_bak + b_stock.len();
        let cur_slice = buf.get(off_in_bak..end).ok_or_else(|| {
            format!(
                "上下文门禁 {} 偏移 0x{:X} 越界，已中止写入",
                sig.id, off_in_bak
            )
        })?;
        if cur_slice != b_stock.as_slice()
            && cur_slice != b_512.as_slice()
            && cur_slice != b_900.as_slice()
        {
            return Err(format!(
                "目标内核 0x{:X} 处字节与门禁 {} 的已知形态不匹配（备份与内核可能版本不一致），已中止写入",
                off_in_bak, sig.id
            ));
        }
        let replacement = match mode {
            ContextMode::Stock => b_stock,
            ContextMode::Unlock512K => b_512,
            ContextMode::Unlock900K => b_900,
        };
        pending.push((sig.desc, off_in_bak, replacement));
    }

    let mut logs = Vec::new();
    for (desc, off_in_bak, replacement) in pending {
        buf[off_in_bak..off_in_bak + replacement.len()].copy_from_slice(&replacement);
        logs.push(format!("{} @{} -> {:?}", desc, off_in_bak, mode));
    }
    Ok(logs)
}

pub fn sync_settings_json_context_window(mode: ContextMode) -> Vec<String> {
    let home = user_home_dir();
    let paths = [
        home.join(".gemini").join("config").join("config.json"),
        home.join(".gemini")
            .join("antigravity-cli")
            .join("settings.json"),
    ];
    let mut logs = Vec::new();
    for sp in &paths {
        let Some(parent) = sp.parent() else { continue };
        if !parent.exists() {
            continue;
        }
        let mut obj: serde_json::Value = if sp.exists() {
            fs::read_to_string(sp)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_else(|| serde_json::json!({}))
        } else {
            serde_json::json!({})
        };

        if let Some(map) = obj.as_object_mut() {
            match mode {
                ContextMode::Stock => {
                    map.remove("contextWindow");
                }
                ContextMode::Unlock512K => {
                    map.insert(
                        "contextWindow".to_string(),
                        serde_json::Value::String("512K".to_string()),
                    );
                }
                ContextMode::Unlock900K => {
                    map.insert(
                        "contextWindow".to_string(),
                        serde_json::Value::String("900K".to_string()),
                    );
                }
            }
            if let Ok(serialized) = serde_json::to_string_pretty(&obj) {
                if fs::write(sp, format!("{}\n", serialized)).is_ok() {
                    logs.push(format!("已同步配置文件: {}", sp.display()));
                }
            }
        }
    }
    logs
}

pub fn execute_patch_operations(
    prompt_patch: Option<&PromptPatch>,
    context_mode: Option<ContextMode>,
) -> Result<Vec<String>, String> {
    let mut logs = Vec::new();
    let mut any_error = None;
    let mut processed_count = 0usize;

    for (id, label, path) in target_binaries() {
        if !path.exists() {
            continue;
        }
        processed_count += 1;
        logs.push(format!("▶ 正在处理: {} ({})", label, path.display()));
        let orig_disk_buf =
            fs::read(&path).map_err(|e| format!("读取目标二进制失败: {}", e))?;
        let mut cur_buf = orig_disk_buf.clone();
        let bak_path = binary_backup_path(&id, &path);
        let legacy_bak = PathBuf::from(format!("{}.bak", path.display()));
        let bak_buf =
            ensure_compatible_binary_backup(&orig_disk_buf, &bak_path, &legacy_bak, &mut logs)?;

        if let Some(patch) = prompt_patch {
            let msg = apply_prompt_patch_to_buffer(&mut cur_buf, &bak_buf, patch)?;
            logs.push(format!("  [PROMPT] {}", msg));
        }
        if let Some(mode) = context_mode {
            let ctx_logs = apply_context_patch_to_buffer(&mut cur_buf, &bak_buf, mode)?;
            for l in ctx_logs {
                logs.push(format!("  [CTX] {}", l));
            }
        }

        match write_binary_with_unlock(&path, &orig_disk_buf, &cur_buf) {
            Ok(written_bytes) => logs.push(format!(
                "  [SUCCESS] 已写入变更 ({} Bytes): {}",
                written_bytes,
                path.display()
            )),
            Err(e) => {
                let err_msg = format!(
                    "  [ERROR] 写入 {} 失败: {}",
                    path.file_name().unwrap_or_default().to_string_lossy(),
                    e
                );
                logs.push(err_msg.clone());
                any_error = Some(err_msg);
            }
        }
    }

    if processed_count == 0 {
        return Err(
            "未检测到任何已安装的 Antigravity 内核文件（已检查桌面端 language_server.exe、独立版 %LOCALAPPDATA%\\agy\\bin\\agy.exe 及 IDE 端）".to_string()
        );
    }

    if let Some(mode) = context_mode {
        for l in sync_settings_json_context_window(mode) {
            logs.push(format!("  [CFG] {}", l));
        }
        let _ = crate::injector::set_hud_context_cap_via_cdp(mode);
    }

    if let Some(err) = any_error {
        return Err(format!("{}\n{}", logs.join("\n"), err));
    }
    Ok(logs)
}

// ============================================================================
// 进程状态检测与辅助管理
// ============================================================================

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct ProcessStatus {
    pub antigravity_app_running: bool,
    pub language_server_running: bool,
}

fn write_binary_with_unlock(
    path: &Path,
    old_buf: &[u8],
    new_buf: &[u8],
) -> std::io::Result<usize> {
    if old_buf == new_buf {
        return Ok(0);
    }

    let stale_path = PathBuf::from(format!("{}.old_run", path.display()));
    let _ = fs::remove_file(&stale_path);

    // 1. 若进程未运行（文件未锁定），直接原位增量写入变更段（<5ms）
    if let Ok(n) = write_changed_ranges_in_place(path, old_buf, new_buf) {
        return Ok(n);
    }

    // 2. 若 language_server 正在运行锁定文件：利用 Windows 允许将运行中 .exe 同目录重命名的特性，
    //    不杀进程（避免正在打开的 Antigravity 页面断连），将旧运行实例改名为 .old_run 后写入新二进制
    if fs::rename(path, &stale_path).is_ok() {
        match fs::write(path, new_buf) {
            Ok(_) => {
                let _ = fs::remove_file(&stale_path);
                return Ok(new_buf.len());
            }
            Err(e) => {
                let _ = fs::rename(&stale_path, path);
                return Err(e);
            }
        }
    }

    // 3. 极端情况（上次遗留的 .old_run 仍被占用）：短暂释放旧进程后再原位写入
    let _ = kill_language_servers();
    for wait_ms in [40u64, 80, 150] {
        std::thread::sleep(Duration::from_millis(wait_ms));
        let _ = fs::remove_file(&stale_path);
        if let Ok(n) = write_changed_ranges_in_place(path, old_buf, new_buf) {
            return Ok(n);
        }
    }

    write_changed_ranges_in_place(path, old_buf, new_buf)
}

fn write_changed_ranges_in_place(
    path: &Path,
    old_buf: &[u8],
    new_buf: &[u8],
) -> std::io::Result<usize> {
    if old_buf.len() != new_buf.len() {
        fs::write(path, new_buf)?;
        return Ok(new_buf.len());
    }
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let len = new_buf.len();
    let mut i = 0;
    let mut total_written = 0usize;

    while i < len {
        if old_buf[i] != new_buf[i] {
            let start = i;
            i += 1;
            while i < len && old_buf[i] != new_buf[i] {
                i += 1;
            }
            file.seek(SeekFrom::Start(start as u64))?;
            file.write_all(&new_buf[start..i])?;
            total_written += i - start;
        } else {
            i += 1;
        }
    }
    file.flush()?;
    Ok(total_written)
}

pub fn check_running_processes() -> ProcessStatus {
    let output = Command::new("tasklist")
        .args(["/NH", "/FO", "CSV"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    let Ok(out) = output else {
        return ProcessStatus::default();
    };
    let text = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
    ProcessStatus {
        antigravity_app_running: text.contains("\"antigravity.exe\""),
        language_server_running: text.contains("\"language_server.exe\"")
            || text.contains("\"language_server_windows_x64.exe\"")
            || text.contains("\"agy.exe\""),
    }
}

pub fn kill_language_servers() -> Vec<String> {
    let mut logs = Vec::new();
    for img in [
        "language_server.exe",
        "language_server_windows_x64.exe",
        "agy.exe",
    ] {
        if let Ok(out) = Command::new("taskkill")
            .args(["/F", "/IM", img])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            if out.status.success() {
                logs.push(format!("已终止进程: {}", img));
            }
        }
    }
    if logs.is_empty() {
        logs.push("当前无运行中的 language_server 进程".to_string());
    }
    logs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_slot(short_name: &str, content: &str, stock_content: Option<&str>) -> TemplateSlot {
        TemplateSlot {
            short_name: short_name.to_string(),
            full_name: format!(
                "google3/third_party/jetski/prompt/template_provider/templates/{}",
                short_name
            ),
            entry_offset: 0,
            data_offset: 0x1000,
            data_length: 128,
            active_bytes: content.len(),
            is_stripped: content.is_empty(),
            is_modified: stock_content.is_some_and(|s| s != content),
            preview: String::new(),
            content: content.to_string(),
            stock_content: stock_content.map(|s| s.to_string()),
        }
    }

    #[test]
    fn test_slot_preferred_copy_and_bundle_formatting() {
        let s1 = make_slot("system_prompts/identity.tmpl", "id-body", Some("id-body"));
        let s2 = make_slot("system_prompts/plugins.tmpl", "", Some("stock-plugins"));
        let s3 = make_slot("system_prompts/empty.tmpl", "", None);

        assert!(!s1.has_distinct_stock_backup());
        assert_eq!(s1.preferred_copy_text(), Some(("id-body", false)));

        assert!(s2.has_distinct_stock_backup());
        assert_eq!(s2.preferred_copy_text(), Some(("stock-plugins", true)));

        assert!(!s3.has_distinct_stock_backup());
        assert_eq!(s3.preferred_copy_text(), None);

        let cur_bundle = format_slots_bundle(&[s1.clone(), s2.clone(), s3.clone()], false);
        assert_eq!(cur_bundle, "=== system_prompts/identity.tmpl (7 B) ===\nid-body");

        let stock_bundle = format_slots_bundle(&[s1, s2, s3], true);
        assert_eq!(
            stock_bundle,
            "=== system_prompts/identity.tmpl (7 B) ===\nid-body\n\n=== system_prompts/plugins.tmpl (13 B) ===\nstock-plugins"
        );
    }

    fn make_inspection(
        gates: Vec<ContextGateHit>,
        native: Option<NativeCheckpointInfo>,
    ) -> BinaryInspection {
        BinaryInspection {
            id: "cli".to_string(),
            label: "test".to_string(),
            path: PathBuf::from("test.exe"),
            exists: true,
            bak_exists: true,
            bak_stale: false,
            bak_auto_refreshed: false,
            file_size_mb: 1.0,
            modified_slot_count: 0,
            stripped_slot_count: 0,
            total_slot_capacity: 0,
            active_slot_bytes: 0,
            slots: Vec::new(),
            context_gates: gates,
            native_checkpoints: native,
            error: None,
        }
    }

    #[test]
    fn test_inspect_native_checkpoint_profiles_and_status_labels() {
        let mut fake_bin = Vec::new();
        fake_bin.extend_from_slice(b"junk json:\"model_profiles,omitempty\" padding\0\0");
        fake_bin.extend_from_slice(
            br#"{
  "base": {
    "checkpoint-variant": "claude-1m_840k"
  },
  "model_profiles": {
    "MODEL_PLACEHOLDER_M400": {
      "CASCADE_USE_EXPERIMENT_CHECKPOINTER": "{\"max_token_limit\": \"256000\", \"enabled\": true}",
      "CASCADE_USE_EXPERIMENT_CHECKPOINTER/claude-1m_840k": "{\"max_token_limit\": \"840000\", \"enabled\": true}"
    },
    "MODEL_PLACEHOLDER_M432": {
      "CASCADE_USE_EXPERIMENT_CHECKPOINTER": "{\"max_token_limit\": \"512000\", \"enabled\": true}"
    },
    "MODEL_PLACEHOLDER_M465": {
      "CASCADE_USE_EXPERIMENT_CHECKPOINTER": "{\"max_token_limit\": \"512000\", \"enabled\": true}"
    }
  }
}trailing_bytes"#,
        );

        let info = inspect_native_checkpoint_profiles(&fake_bin).expect("应解析出 model_profiles");
        assert_eq!(info.primary_limit, 512_000);
        assert_eq!(info.primary_profile_count, 2);
        assert_eq!(info.total_profiles, 3);
        assert_eq!(info.variant_name.as_deref(), Some("claude-1m_840k"));
        assert_eq!(info.variant_limit, Some(840_000));

        // 即使旧版 GetCheckpointConfig 256K 兜底门禁仍存在，现代内核也应识别为原生 512K 默认
        let modern = make_inspection(
            vec![ContextGateHit {
                id: "cli_main_256k_cap",
                desc: "legacy fallback",
                mode: ContextMode::Stock,
                offset: 0x100,
            }],
            Some(info),
        );
        assert!(modern.has_native_512k());
        assert_eq!(modern.native_default_tokens(), Some(512_000));
        assert_eq!(modern.context_status_short(), "512K 原生默认");
        assert!(modern.context_status_detail().contains("claude-1m_840k"));

        let legacy_cli = make_inspection(
            vec![ContextGateHit {
                id: "cli_main_256k_cap",
                desc: "legacy cli",
                mode: ContextMode::Stock,
                offset: 0x100,
            }],
            None,
        );
        assert!(!legacy_cli.has_native_512k());
        assert_eq!(legacy_cli.context_status_short(), "256K 默认");

        let legacy_ide = make_inspection(
            vec![ContextGateHit {
                id: "ide_main_128k_cap",
                desc: "legacy ide",
                mode: ContextMode::Stock,
                offset: 0x200,
            }],
            None,
        );
        assert_eq!(legacy_ide.context_status_short(), "128K 默认");

        let unknown = make_inspection(Vec::new(), None);
        assert_eq!(unknown.context_status_short(), "官方默认");
    }

    #[test]
    fn test_v237_serializer_signature_roundtrip() {
        let mut bak = vec![0x90u8; 32];
        let v237_stock = hex::decode("4889442470488b8c24a00100008908b830000000").unwrap();
        bak.extend_from_slice(&v237_stock);
        bak.extend_from_slice(&[0xccu8; 16]);

        let mut cur = bak.clone();
        let hits0 = inspect_context_state(&cur);
        assert_eq!(hits0.len(), 1);
        assert_eq!(hits0[0].id, "cli_serializer_max_ctx");
        assert_eq!(hits0[0].mode, ContextMode::Stock);

        let logs = apply_context_patch_to_buffer(&mut cur, &bak, ContextMode::Unlock900K).unwrap();
        assert_eq!(logs.len(), 1);
        let hits1 = inspect_context_state(&cur);
        assert_eq!(hits1.len(), 1);
        assert_eq!(hits1[0].mode, ContextMode::Unlock900K);

        let _ = apply_context_patch_to_buffer(&mut cur, &bak, ContextMode::Stock).unwrap();
        assert_eq!(cur, bak);
    }

    fn build_fake_pe_binary(
        timestamp: u32,
        templates: &[(&str, &str)],
        gate_offset_pad: usize,
    ) -> Vec<u8> {
        const PE_OFF: usize = 0x80;
        const OPT_HDR_SIZE: usize = 240;
        const SIZE_OF_HEADERS: usize = 0x200;
        const IMAGE_BASE: u64 = 0x0000_0001_4000_0000;
        const SEC_VADDR: u32 = 0x1000;
        const SEC_RAW_PTR: u32 = SIZE_OF_HEADERS as u32;
        const FULL_PREFIX: &str =
            "google3/third_party/jetski/prompt/template_provider/templates/";

        let mut sec = Vec::new();
        let mut meta = Vec::new();

        for (short, body) in templates {
            let full = format!("{}{}", FULL_PREFIX, short);
            let name_rel = sec.len();
            sec.extend_from_slice(full.as_bytes());
            sec.push(0);
            let data_rel = sec.len();
            sec.extend_from_slice(body.as_bytes());
            sec.push(0);
            meta.push((name_rel, full.len(), data_rel, body.len()));
        }

        // 对齐到 8 字节后写入 Go embed.FS 48B 槽位数组
        while sec.len() % 8 != 0 {
            sec.push(0);
        }
        for (name_rel, name_len, data_rel, data_len) in meta {
            let name_va = IMAGE_BASE + (SEC_VADDR as u64) + (name_rel as u64);
            let data_va = IMAGE_BASE + (SEC_VADDR as u64) + (data_rel as u64);
            sec.extend_from_slice(&name_va.to_le_bytes());
            sec.extend_from_slice(&(name_len as u64).to_le_bytes());
            sec.extend_from_slice(&data_va.to_le_bytes());
            sec.extend_from_slice(&(data_len as u64).to_le_bytes());
            sec.extend_from_slice(&[0u8; 16]);
        }

        sec.extend(std::iter::repeat_n(0x90u8, gate_offset_pad));
        let stock_gate = hex::decode(CONTEXT_SIGNATURES[0].stock_hexes[0]).unwrap();
        sec.extend_from_slice(&stock_gate);
        sec.extend_from_slice(&[0xccu8; 32]);

        let mut buf = vec![0u8; SIZE_OF_HEADERS + sec.len()];
        buf[0..2].copy_from_slice(b"MZ");
        buf[0x3c..0x40].copy_from_slice(&(PE_OFF as u32).to_le_bytes());
        buf[PE_OFF..PE_OFF + 4].copy_from_slice(b"PE\0\0");
        buf[PE_OFF + 6..PE_OFF + 8].copy_from_slice(&1u16.to_le_bytes());
        buf[PE_OFF + 8..PE_OFF + 12].copy_from_slice(&timestamp.to_le_bytes());
        buf[PE_OFF + 20..PE_OFF + 22].copy_from_slice(&(OPT_HDR_SIZE as u16).to_le_bytes());

        let opt_off = PE_OFF + 24;
        buf[opt_off..opt_off + 2].copy_from_slice(&0x020bu16.to_le_bytes());
        buf[opt_off + 24..opt_off + 32].copy_from_slice(&IMAGE_BASE.to_le_bytes());
        buf[opt_off + 60..opt_off + 64].copy_from_slice(&(SIZE_OF_HEADERS as u32).to_le_bytes());

        let sec_hdr_off = opt_off + OPT_HDR_SIZE;
        buf[sec_hdr_off..sec_hdr_off + 6].copy_from_slice(b".rdata");
        let sec_len = sec.len() as u32;
        buf[sec_hdr_off + 8..sec_hdr_off + 12].copy_from_slice(&sec_len.to_le_bytes());
        buf[sec_hdr_off + 12..sec_hdr_off + 16].copy_from_slice(&SEC_VADDR.to_le_bytes());
        buf[sec_hdr_off + 16..sec_hdr_off + 20].copy_from_slice(&sec_len.to_le_bytes());
        buf[sec_hdr_off + 20..sec_hdr_off + 24].copy_from_slice(&SEC_RAW_PTR.to_le_bytes());

        buf[SIZE_OF_HEADERS..].copy_from_slice(&sec);
        buf
    }

    #[test]
    fn test_stale_backup_ignored_on_inspection_and_no_false_modified() {
        let v1_bak = build_fake_pe_binary(
            100,
            &[
                ("system_prompts/identity.tmpl", "identity-body-v1"),
                ("system_prompts/artifacts.tmpl", "old-artifacts-body-length-28"),
                ("system_prompts/guidelines.tmpl", "same-guidelines-content"),
            ],
            16,
        );
        let v2_cur = build_fake_pe_binary(
            200,
            &[
                ("system_prompts/identity.tmpl", "identity-body-v1"),
                ("system_prompts/artifacts.tmpl", "new-artifacts-shorter"),
                ("system_prompts/guidelines.tmpl", "same-guidelines-content"),
            ],
            48,
        );

        let insp = inspect_binary_buffer(
            "cli".to_string(),
            "test".to_string(),
            PathBuf::from("language_server.exe"),
            &v2_cur,
            &[v1_bak],
        );
        assert!(insp.bak_exists);
        assert!(insp.bak_stale, "旧版本备份应被标记为过期");
        assert_eq!(insp.modified_slot_count, 0, "新版官方原版不应误报已修改");
        assert!(insp.is_prompt_stock());
        assert!(insp.slots.iter().all(|s| !s.is_modified && s.stock_content.is_none()));
    }

    #[test]
    fn test_compatible_backup_detects_modified_and_provides_stock_content() {
        let v2_bak = build_fake_pe_binary(
            200,
            &[
                ("system_prompts/identity.tmpl", "identity-body-v2"),
                ("system_prompts/artifacts.tmpl", "new-artifacts-original-body"),
            ],
            32,
        );
        let mut v2_patched = v2_bak.clone();
        let mut patch = PromptPatch {
            name: "strip-artifacts".to_string(),
            slots: BTreeMap::new(),
        };
        patch
            .slots
            .insert("system_prompts/artifacts.tmpl".to_string(), String::new());
        apply_prompt_patch_to_buffer(&mut v2_patched, &v2_bak, &patch).unwrap();

        let insp = inspect_binary_buffer(
            "cli".to_string(),
            "test".to_string(),
            PathBuf::from("language_server.exe"),
            &v2_patched,
            &[v2_bak],
        );
        assert!(insp.bak_exists);
        assert!(!insp.bak_stale);
        assert_eq!(insp.modified_slot_count, 1);
        assert_eq!(insp.stripped_slot_count, 1);
        let art = insp
            .slots
            .iter()
            .find(|s| s.short_name == "system_prompts/artifacts.tmpl")
            .unwrap();
        assert!(art.is_modified);
        assert!(art.is_stripped);
        assert_eq!(
            art.stock_content.as_deref(),
            Some("new-artifacts-original-body")
        );
    }

    #[test]
    fn test_cross_version_patch_refused_without_corrupting_buffer() {
        let v1_bak = build_fake_pe_binary(
            100,
            &[
                ("system_prompts/identity.tmpl", "identity-body"),
                ("system_prompts/artifacts.tmpl", "old-artifacts-body-1234567890"),
            ],
            16,
        );
        let v2_cur = build_fake_pe_binary(
            200,
            &[
                ("system_prompts/identity.tmpl", "identity-body"),
                ("system_prompts/artifacts.tmpl", "new-artifacts-body"),
            ],
            64,
        );

        let mut cur_for_prompt = v2_cur.clone();
        assert!(apply_prompt_patch_to_buffer(&mut cur_for_prompt, &v1_bak, &PromptPatch::stock()).is_err());
        assert_eq!(cur_for_prompt, v2_cur, "跨版本提示词写入被拒绝后目标缓冲必须保持原样");

        let mut cur_for_ctx = v2_cur.clone();
        assert!(apply_context_patch_to_buffer(&mut cur_for_ctx, &v1_bak, ContextMode::Unlock900K).is_err());
        assert_eq!(cur_for_ctx, v2_cur, "跨版本上下文写入被拒绝后目标缓冲必须保持原样");

        // 即使长度完全一致，若门禁偏移位置字节不匹配也必须原子拒绝写入
        let stock_gate = hex::decode(CONTEXT_SIGNATURES[0].stock_hexes[0]).unwrap();
        let mut fake_bak = vec![0x90u8; 64];
        fake_bak[8..8 + stock_gate.len()].copy_from_slice(&stock_gate);
        let mut shifted_cur = vec![0x90u8; 64];
        shifted_cur[24..24 + stock_gate.len()].copy_from_slice(&stock_gate);
        let before = shifted_cur.clone();
        assert!(apply_context_patch_to_buffer(&mut shifted_cur, &fake_bak, ContextMode::Unlock900K).is_err());
        assert_eq!(shifted_cur, before);
    }

    #[test]
    fn test_ensure_compatible_backup_auto_refreshes_clean_update_and_blocks_dirty_binary() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "agy_tool_bak_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let bak_path = tmp_dir.join("language_server.exe.bak");
        let legacy_path = tmp_dir.join("legacy.bak");

        let v1_bak = build_fake_pe_binary(
            100,
            &[
                ("system_prompts/identity.tmpl", "identity-v1"),
                ("system_prompts/artifacts.tmpl", "artifacts-v1-old-body"),
            ],
            16,
        );
        let v2_clean = build_fake_pe_binary(
            200,
            &[
                ("system_prompts/identity.tmpl", "identity-v2"),
                ("system_prompts/artifacts.tmpl", "artifacts-v2-new-body-longer"),
            ],
            48,
        );

        // 场景 1：旧版 .bak + 纯净新版内核 -> 自动刷新 .bak 并支持完整打补丁/还原闭环
        fs::write(&bak_path, &v1_bak).unwrap();
        let mut logs = Vec::new();
        let refreshed_bak =
            ensure_compatible_binary_backup(&v2_clean, &bak_path, &legacy_path, &mut logs).unwrap();
        assert_eq!(refreshed_bak, v2_clean);
        assert_eq!(fs::read(&bak_path).unwrap(), v2_clean);
        assert!(logs.iter().any(|l| l.contains("已自动刷新")));

        let mut working = v2_clean.clone();
        let mut patch = PromptPatch {
            name: "strip".to_string(),
            slots: BTreeMap::new(),
        };
        patch
            .slots
            .insert("system_prompts/artifacts.tmpl".to_string(), String::new());
        apply_prompt_patch_to_buffer(&mut working, &refreshed_bak, &patch).unwrap();
        apply_context_patch_to_buffer(&mut working, &refreshed_bak, ContextMode::Unlock900K)
            .unwrap();
        assert_ne!(working, v2_clean);

        apply_prompt_patch_to_buffer(&mut working, &refreshed_bak, &PromptPatch::stock()).unwrap();
        apply_context_patch_to_buffer(&mut working, &refreshed_bak, ContextMode::Stock).unwrap();
        assert_eq!(working, v2_clean);

        // 场景 2：旧版 .bak + 已带补丁的脏新版内核 -> 拒绝用旧 .bak 写入，也绝不用脏内核覆写 .bak
        let mut v2_dirty = v2_clean.clone();
        apply_prompt_patch_to_buffer(&mut v2_dirty, &v2_clean, &patch).unwrap();
        fs::write(&bak_path, &v1_bak).unwrap();
        let mut dirty_logs = Vec::new();
        let err = ensure_compatible_binary_backup(&v2_dirty, &bak_path, &legacy_path, &mut dirty_logs);
        assert!(err.is_err());
        assert_eq!(fs::read(&bak_path).unwrap(), v1_bak);

        // 场景 3：扫描阶段遇到过期的 backup/*.bak 且当前内核纯净 -> 自动刷新；若当前内核已脏则保留过期告警不覆写
        let mut clean_insp = inspect_binary_buffer(
            "cli".to_string(),
            "test".to_string(),
            PathBuf::from("language_server.exe"),
            &v2_clean,
            std::slice::from_ref(&v1_bak),
        );
        assert!(clean_insp.bak_stale);
        assert!(refresh_stale_binary_backup_if_needed(&v2_clean, &bak_path, &mut clean_insp));
        assert!(!clean_insp.bak_stale);
        assert!(clean_insp.bak_auto_refreshed);
        assert_eq!(fs::read(&bak_path).unwrap(), v2_clean);

        fs::write(&bak_path, &v1_bak).unwrap();
        let mut dirty_insp = inspect_binary_buffer(
            "cli".to_string(),
            "test".to_string(),
            PathBuf::from("language_server.exe"),
            &v2_dirty,
            std::slice::from_ref(&v1_bak),
        );
        assert!(dirty_insp.bak_stale);
        assert!(!refresh_stale_binary_backup_if_needed(&v2_dirty, &bak_path, &mut dirty_insp));
        assert!(dirty_insp.bak_stale);
        assert!(!dirty_insp.bak_auto_refreshed);
        assert_eq!(fs::read(&bak_path).unwrap(), v1_bak);

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
