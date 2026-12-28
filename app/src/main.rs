// SPDX-License-Identifier: MIT
//! LBF Copy — copy/move queue with verification, pause/resume and crash-safe journals.
//!
//! Command line (forwarded to a running instance):
//!   lbfcopy paste <folder>            paste the clipboard's files (cut = move)
//!   lbfcopy copy <source>… <folder>
//!   lbfcopy move <source>… <folder>
#![windows_subsystem = "windows"]

mod engine;
mod gui;

use lbf_core::{AppPaths, CommonSettings, ToolInfo, settings as cfg, single_instance};

pub const TOOL: ToolInfo = ToolInfo { id: "copy", name: "LBF Copy", version: env!("CARGO_PKG_VERSION") };
pub const WINDOW_CLASS: &str = "LBF.Copy.Main";
const FTL: &[(&str, &str)] = &[("en", include_str!("../i18n/en/lbfcopy.ftl")), ("fa", include_str!("../i18n/fa/lbfcopy.ftl"))];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let paths = AppPaths::new(TOOL.id);
    let mut common: CommonSettings = cfg::load(&paths.common_file);
    if let Ok(l) = std::env::var("LBF_LANG") {
        common.language = Some(l);
    }
    match std::env::var("LBF_THEME").as_deref() {
        Ok("dark") => common.theme = lbf_core::ThemePref::Dark,
        Ok("light") => common.theme = lbf_core::ThemePref::Light,
        _ => {}
    }
    lbf_i18n::init(FTL, common.language.as_deref());
    lbf_core::crash::install(TOOL, &paths);
    // Resolve relative paths here: the primary instance may have another working directory.
    let args: Vec<String> = args
        .into_iter()
        .map(|a| {
            if matches!(a.as_str(), "paste" | "copy" | "move" | "copyto" | "moveto") || a.starts_with("--") {
                a
            } else {
                std::path::absolute(&a).map(|p| p.display().to_string()).unwrap_or(a)
            }
        })
        .collect();
    let instance = single_instance::SingleInstance::acquire(TOOL.id);
    if !instance.is_primary() {
        single_instance::forward_to_primary(WINDOW_CLASS, &args);
        return;
    }
    let _com = lbf_win::com::ComGuard::sta();
    lbf_ui::init(common.theme);
    gui::run(paths, args);
}
