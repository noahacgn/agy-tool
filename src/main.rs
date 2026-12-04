mod asar;
mod gui;
mod injector;
mod patcher;
mod plugins;
mod presets;

use eframe::egui;
use gui::{AgyToolApp, MainTab};
use injector::{
    hot_inject_via_cdp, hot_remove_via_cdp, inspect_hud_state, install_composer_hud,
    restore_stock_asar,
};
use patcher::{execute_patch_operations, inspect_all_binaries, ContextMode, PromptPatch};
use plugins::{
    detect_node, inspect_all_plugins, inspect_permission_optimization, install_all_plugins,
    plugins_root_dir, run_plugin_smoke_checks, uninstall_all_plugins,
};
use presets::{discover_presets, match_binary_to_preset, resolve_preset};

fn print_cli_status() {
    let presets = discover_presets();
    let node = detect_node();

    println!("=========================================================================");
    println!(" AGY-TOOL v2.0 // Antigravity 合规插件中心、状态栏与内核扫描");
    println!("=========================================================================");

    println!("\n▶ 合规插件运行环境 (~/.gemini/config/plugins/)");
    println!("  安装目录: {}", plugins_root_dir().display());
    println!(
        "  Node.js: {} (PATH={}, 版本={})",
        node.runnable_exe(),
        node.in_path,
        node.version.as_deref().unwrap_or("未检测到")
    );

    let perm = inspect_permission_optimization();
    println!(
        "  权限预授权: codemode白名单={}, 跨目录与.gitignore免弹窗={}",
        perm.codemode_preauthorized, perm.non_workspace_and_gitignore_allowed
    );

    for p in inspect_all_plugins(&node) {
        let status = if !p.installed {
            "未安装"
        } else if !p.files_match {
            "已安装 (有更新)"
        } else if p.enabled {
            "已启用 (最新)"
        } else {
            "已安装 (已停用)"
        };
        println!("  - {:<18} [{}] -> {}", p.dir_name, status, p.install_dir.display());
    }

    println!("\n▶ Antigravity 二进制内核检测");
    for bin in inspect_all_binaries() {
        println!("\n  ● {}", bin.label);
        println!("    路径: {}", bin.path.display());
        if !bin.exists {
            println!("    [未安装]");
            continue;
        }
        println!(
            "    备份: {}",
            if bin.bak_auto_refreshed {
                "已自动刷新为当前版本 (backup/*.bak)"
            } else if bin.bak_stale {
                "检测到旧版本备份 (backup/*.bak 已过期，因当前内核含修改未自动覆盖)"
            } else if bin.bak_exists {
                "已存在 (backup/*.bak)"
            } else {
                "尚未创建 (首次修改时自动备份到 backup/)"
            }
        );
        let matched = match_binary_to_preset(&bin.slots, &presets).map(|p| p.name.as_str());
        println!("    提示词状态: {}", bin.prompt_status_label(matched));
        println!(
            "    embed.FS 容量: {:.1} KB 有效 / {:.1} KB 总计 ({} 个模板槽位)",
            bin.active_slot_bytes as f64 / 1024.0,
            bin.total_slot_capacity as f64 / 1024.0,
            bin.slots.len()
        );
        println!("    上下文状态: {}", bin.context_status_short());
        if let Some(ref info) = bin.native_checkpoints {
            let mut detail = format!(
                "    内置模型默认 (model_profiles): 主流 {} ({} token, {}/{} 组)",
                patcher::format_token_cap_k(info.primary_limit),
                info.primary_limit,
                info.primary_profile_count,
                info.total_profiles
            );
            if let (Some(ref vname), Some(vlim)) = (&info.variant_name, info.variant_limit) {
                detail.push_str(&format!(
                    " | 变体 {}: {} ({} token)",
                    vname,
                    patcher::format_token_cap_k(vlim),
                    vlim
                ));
            }
            println!("{}", detail);
        }
        for g in &bin.context_gates {
            let gate_label = if bin.has_native_512k() && g.mode == ContextMode::Stock {
                "旧版兜底门禁"
            } else {
                "上下文门禁"
            };
            println!(
                "    {}: [{}] ({} @0x{:X})",
                gate_label,
                g.mode.label(),
                g.desc,
                g.offset
            );
        }
    }

    let hud = inspect_hud_state();
    println!("\n▶ Antigravity Desktop 前端包 (app.asar)");
    println!("  路径: {}", hud.asar_path.display());
    println!("  版本: {}", if hud.app_version.is_empty() { "-" } else { &hud.app_version });
    println!("  状态: {}", hud.state.label());
    if hud.bak_auto_refreshed {
        println!("  备份: 已自动刷新为当前版本 (backup/app.asar.bak)");
    }
    println!(
        "  CDP 端口: {}",
        hud.cdp_port
            .map(|p| format!("127.0.0.1:{} (在线)", p))
            .unwrap_or_else(|| "未检测到活动端口".to_string())
    );
    println!(
        "  圆圈旁常驻数值: {}",
        if hud.show_ctx_text {
            "开启"
        } else {
            "关闭 (仅显示圆圈)"
        }
    );
    println!();
}

fn print_help() {
    println!(
        "\
AGY-TOOL v2.0 — Antigravity 合规增强中心 (Codemode / Output Guard / 512K Rehydrate) 与工具箱

用法:
  agy-tool.exe                                  # 启动独立轻量高密度 GUI 面板 (默认)
  agy-tool.exe --status | --inspect             # 扫描合规插件、Node 环境、内核与 HUD 状态 (自动刷新过期备份)
  agy-tool.exe --install-plugins                # 一键安装并启用全部 3 个合规插件 (0 改二进制)
  agy-tool.exe --uninstall-plugins              # 一键卸载全部合规插件并清理 config.json
  agy-tool.exe --check-plugins                  # 实机冒烟检测已安装插件的 MCP 握手与 Hook 响应
  agy-tool.exe --inject-hud                     # 注入底部 Request Review 左侧 HUD (自动清理旧版顶栏)
  agy-tool.exe --hot-hud                        # 仅通过 CDP 向运行中窗口实时热注入底部 HUD
  agy-tool.exe --restore-hud                    # 卸载 HUD 并还原官方纯净 app.asar

旧版高风险二进制补丁选项 (读取同级 presets/ 目录，备份至 backup/):
  agy-tool.exe --prompt <preset|restore>        # 应用 presets/ 下的预设目录，或 restore 还原官方原版
  agy-tool.exe --context <512k|900k|restore>    # 单独切换上下文窗口门禁档位
  agy-tool.exe --full                           # 解锁 900K 上下文 + 底部 HUD (可配合 --prompt)
  agy-tool.exe --restore                        # 一键全部恢复官方默认状态"
    );
}

fn launch_gui(dump_ui_path: Option<String>, initial_tab: MainTab) -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("AGY-TOOL v2.0 — Antigravity 合规增强中心与工具箱")
            .with_inner_size([1060.0, 640.0])
            .with_min_inner_size([940.0, 580.0]),
        ..Default::default()
    };
    eframe::run_native(
        "agy-tool",
        options,
        Box::new(move |cc| Ok(Box::new(AgyToolApp::new(cc, dump_ui_path, initial_tab)))),
    )
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || (args.len() == 1 && args[0] == "--gui") {
        if let Err(e) = launch_gui(None, MainTab::ComplianceHub) {
            eprintln!("GUI 启动失败: {}", e);
            std::process::exit(1);
        }
        return;
    }
    if (args.len() == 2 || args.len() == 3) && args[0] == "--dump-ui" {
        let tab = if args.get(2).is_some_and(|s| s.eq_ignore_ascii_case("legacy")) {
            MainTab::LegacyBinaryPatch
        } else {
            MainTab::ComplianceHub
        };
        let _ = launch_gui(Some(args[1].clone()), tab);
        return;
    }

    let mut inspect_only = false;
    let mut do_install_plugins = false;
    let mut do_uninstall_plugins = false;
    let mut do_check_plugins = false;
    let mut full_restore = false;
    let mut full_recommended = false;
    let mut preset_query: Option<String> = None;
    let mut restore_all_prompts = false;
    let mut context_mode: Option<ContextMode> = None;
    let mut do_inject_hud = false;
    let mut do_hot_hud = false;
    let mut do_restore_hud = false;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--help" | "-h" => {
                print_help();
                return;
            }
            "--inspect" | "-i" | "--status" | "--plugin-status" => {
                inspect_only = true;
            }
            "--install-plugins" => {
                do_install_plugins = true;
            }
            "--uninstall-plugins" => {
                do_uninstall_plugins = true;
            }
            "--check-plugins" => {
                do_check_plugins = true;
            }
            "--restore" | "--reset" => {
                full_restore = true;
            }
            "--full" | "--recommended" => {
                full_recommended = true;
            }
            "--inject-hud" | "--hud" => {
                do_inject_hud = true;
            }
            "--hot-hud" => {
                do_hot_hud = true;
            }
            "--restore-hud" => {
                do_restore_hud = true;
            }
            "--prompt" | "-p" => {
                i += 1;
                if let Some(val) = args.get(i) {
                    if matches!(
                        val.trim().to_ascii_lowercase().as_str(),
                        "0" | "restore" | "stock" | "reset"
                    ) {
                        restore_all_prompts = true;
                    } else {
                        preset_query = Some(val.clone());
                    }
                }
            }
            "--context" | "-c" => {
                i += 1;
                if let Some(val) = args.get(i) {
                    context_mode = ContextMode::from_cli_str(val);
                    if context_mode.is_none() {
                        eprintln!("无效的 --context 参数: {}", val);
                        std::process::exit(1);
                    }
                }
            }
            _ if a.starts_with("--prompt=") => {
                let val = &a["--prompt=".len()..];
                if matches!(
                    val.trim().to_ascii_lowercase().as_str(),
                    "0" | "restore" | "stock" | "reset"
                ) {
                    restore_all_prompts = true;
                } else {
                    preset_query = Some(val.to_string());
                }
            }
            _ if a.starts_with("--context=") => {
                let val = &a["--context=".len()..];
                context_mode = ContextMode::from_cli_str(val);
            }
            _ => {
                eprintln!("未知参数: {} (使用 --help 查看帮助)", a);
                std::process::exit(1);
            }
        }
        i += 1;
    }

    if inspect_only {
        print_cli_status();
        return;
    }

    if do_install_plugins {
        let node = detect_node();
        match install_all_plugins(&node) {
            Ok(logs) => {
                for l in logs {
                    println!("{}", l);
                }
            }
            Err(e) => {
                eprintln!("✖ 安装合规插件失败: {}", e);
                std::process::exit(1);
            }
        }
        for l in run_plugin_smoke_checks(&node) {
            println!("{}", l);
        }
        return;
    }

    if do_uninstall_plugins {
        match uninstall_all_plugins() {
            Ok(logs) => {
                for l in logs {
                    println!("{}", l);
                }
            }
            Err(e) => {
                eprintln!("✖ 卸载合规插件失败: {}", e);
                std::process::exit(1);
            }
        }
        return;
    }

    if do_check_plugins {
        let node = detect_node();
        for l in run_plugin_smoke_checks(&node) {
            println!("{}", l);
        }
        return;
    }

    let mut prompt_patch: Option<PromptPatch> = None;

    if full_recommended {
        context_mode = Some(ContextMode::Unlock900K);
        do_inject_hud = true;
    }

    if full_restore {
        restore_all_prompts = true;
        context_mode = Some(ContextMode::Stock);
        do_restore_hud = true;
    }

    if restore_all_prompts {
        prompt_patch = Some(PromptPatch::stock());
    } else if let Some(q) = preset_query {
        match resolve_preset(&q) {
            Ok(p) => prompt_patch = Some(p.to_patch()),
            Err(e) => {
                eprintln!("✖ {}", e);
                std::process::exit(1);
            }
        }
    }

    if prompt_patch.is_some() || context_mode.is_some() {
        match execute_patch_operations(prompt_patch.as_ref(), context_mode) {
            Ok(logs) => {
                for l in logs {
                    println!("{}", l);
                }
            }
            Err(e) => {
                eprintln!("{}", e);
                std::process::exit(1);
            }
        }
    }

    if do_inject_hud {
        if full_recommended && !inspect_hud_state().asar_exists {
            println!("ℹ 未检测到桌面版客户端 (app.asar)，已跳过桌面状态栏注入。");
        } else {
            match install_composer_hud() {
                Ok(logs) => {
                    for l in logs {
                        println!("{}", l);
                    }
                }
                Err(e) => {
                    eprintln!("✖ HUD 注入失败: {}", e);
                    std::process::exit(1);
                }
            }
        }
    }

    if do_hot_hud {
        match hot_inject_via_cdp() {
            Ok(n) => println!(
                "⚡ CDP 实时热替换完成，已在 {} 个窗口清理旧版顶栏并挂载底部 Request Review 左侧 HUD。",
                n
            ),
            Err(e) => {
                eprintln!("✖ CDP 热注入失败: {}", e);
                std::process::exit(1);
            }
        }
    }

    if do_restore_hud {
        if full_restore && !inspect_hud_state().asar_exists {
            println!("ℹ 未检测到桌面版客户端 (app.asar)，已跳过 app.asar 还原。");
        } else {
            match restore_stock_asar() {
                Ok(logs) => {
                    for l in logs {
                        println!("{}", l);
                    }
                }
                Err(e) => {
                    eprintln!("✖ 还原 app.asar 失败: {}", e);
                    std::process::exit(1);
                }
            }
            let _ = hot_remove_via_cdp();
        }
    }
}
