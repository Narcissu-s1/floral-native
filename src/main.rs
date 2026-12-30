//! 花笺 · 全原生 Windows 版程序入口。
//!
//! 职责：声明各模块、处理命令行参数、初始化共享存储与配置、单实例检查，
//! 然后启动宿主窗口并进入 Win32 消息循环。所有窗口都生存在同一 UI 线程上。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod host;
mod icons;
mod library;
mod locale;
mod pad;
mod preview;
mod shared;
mod storage;
mod text;

use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

/// 把字符串转换成以 0 结尾的 UTF-16，供 Win32 宽字符接口使用
fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 以错误图标消息框提示启动失败原因
fn show_fatal_error(message: &str) {
    let caption = to_wide(locale::tr("花笺 · 启动失败"));
    let text = to_wide(message);
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn main() {
    // 尽早声明按显示器 DPI 感知，避免 150% 缩放下界面被系统位图拉伸发虚
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let args: Vec<String> = std::env::args().collect();

    // 显式的文件关联管理入口（--register-file-assoc / --unregister-file-assoc / --file-assoc-status）：
    // 由用户主动执行，处理完直接退出，不进入单实例判断也不初始化数据目录
    if let Some(code) = host::run_file_assoc_cli(&args) {
        std::process::exit(code);
    }

    // 更新前退出入口（--prepare-update）：只向已运行实例发送退出意图并等待结果，不启动 GUI
    if let Some(code) = host::run_prepare_update_cli(&args) {
        std::process::exit(code);
    }

    // 单实例检查放在最前面：已有实例在运行时，把命令行中的文件转发给它并直接退出，
    // 避免第二实例触碰配置与数据目录
    if host::acquire_single_instance(&args) {
        return;
    }

    // 显式初始化存储与配置：失败时提示并退出，不静默回退临时库，也不覆盖损坏的配置
    if let Err(message) = shared::init() {
        show_fatal_error(&message);
        std::process::exit(1);
    }
    // 配置已载入内存：把 UI 线程的语言标志设为 cfg.locale，后续绘制只读这个线程本地标志
    locale::set_from_locale(&shared::config().locale);

    let silent = args.iter().any(|arg| arg == "--silent");
    let startup_file = host::extract_file_arg(&args);

    // 创建隐藏宿主窗口、托盘图标与全局热键；失败时提示并退出
    if let Err(message) = host::init(startup_file, silent) {
        show_fatal_error(&message);
        std::process::exit(1);
    }

    // 进入 UI 线程消息循环，直到收到退出请求
    host::run_message_loop();
}
