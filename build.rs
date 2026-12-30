//! 构建脚本：将应用图标和 Cargo 版本信息嵌入 Windows 可执行文件。
//!
//! 做法：优先复用本机已装的 Windows SDK `rc.exe`，把只含 ASCII 相对路径的
//! 资源脚本编译为 `.res`，再通过 `cargo:rustc-link-arg-bins` 交给链接器合并进 exe。
//! 不引入任何新依赖；找不到 `rc.exe` 或编译失败时只输出提示并跳过嵌入，
//! 保证没有 SDK 的环境仍能编译（运行时宿主类与托盘会走原有降级图标）。

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

/// 资源脚本中的图标资源 ID：必须与 `src/host.rs` 的 `APP_ICON_ID` 保持一致
const APP_ICON_ID: u32 = 1;

fn main() {
    // 构建脚本与图标文件变化时重新运行；SDK 定位相关的环境变量变化时也重新运行
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    for var in [
        "RC",
        "WindowsSdkDir",
        "WindowsSDKVersion",
        "WindowsSdkBinPath",
        "WindowsSdkVerBinPath",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }

    // 仅 Windows 目标需要嵌入图标资源
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = match env::var_os("CARGO_MANIFEST_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => return,
    };
    let assets_dir = manifest_dir.join("assets");
    if !assets_dir.join("icon.ico").is_file() {
        println!("cargo:warning=未找到 assets/icon.ico，跳过嵌入应用图标资源");
        return;
    }
    let out_dir = match env::var_os("OUT_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => return,
    };

    // 查找资源编译器；找不到时保持可编译，运行时使用降级图标
    let rc_exe = match find_rc_exe() {
        Some(path) => path,
        None => {
            println!(
                "cargo:warning=未找到 Windows SDK rc.exe，跳过嵌入应用图标资源（程序仍可编译，运行时使用降级图标）"
            );
            return;
        }
    };

    // 资源脚本写到 OUT_DIR；脚本内容只用 ASCII 与相对文件名 "icon.ico"，
    // 并让 rc.exe 以 assets 目录为工作目录解析图标。
    // 这样项目路径含空格或中文时，rc.exe 无需解析脚本内的非 ASCII 路径，也不依赖 shell 转义。
    let rc_script = out_dir.join("floral_icon.rc");
    let res_file = out_dir.join("floral_icon.res");
    let version = env!("CARGO_PKG_VERSION");
    let numeric = format!(
        "{},{},{},0",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH"),
    );
    let script = format!(
        r#"{APP_ICON_ID} ICON "icon.ico"
1 VERSIONINFO
FILEVERSION {numeric}
PRODUCTVERSION {numeric}
FILEOS 0x40004
FILETYPE 1
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "FileDescription", "Floral Native\0"
            VALUE "FileVersion", "{version}\0"
            VALUE "ProductName", "Floral Native\0"
            VALUE "ProductVersion", "{version}\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    );
    if let Err(err) = fs::write(&rc_script, script) {
        println!("cargo:warning=写入图标资源脚本失败（{err}），跳过嵌入应用图标资源");
        return;
    }
    // 删除上次构建留下的 .res，避免 rc 异常时误用旧资源
    let _ = fs::remove_file(&res_file);

    let output = Command::new(&rc_exe)
        .current_dir(&assets_dir)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_file)
        .arg(&rc_script)
        .output();
    let output = match output {
        Ok(output) => output,
        Err(err) => {
            println!("cargo:warning=运行 rc.exe 失败（{err}），跳过嵌入应用图标资源");
            return;
        }
    };
    if !output.status.success() || !res_file.is_file() {
        let detail = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
        println!(
            "cargo:warning=rc.exe 编译图标资源失败（{}）{detail}，跳过嵌入应用图标资源",
            output.status
        );
        return;
    }

    // 把编译好的资源文件交给链接器合并进 exe。
    // 路径可能含空格或中文；cargo 指令按整行取值、rustc 以参数数组直传 link.exe，不经过 shell 分词。
    println!("cargo:rustc-link-arg-bins={}", res_file.display());
}

/// 查找本机可用的 Windows SDK 资源编译器 `rc.exe`。
///
/// 查找顺序：
/// 1. 显式设置的 `RC` 环境变量（指向 rc.exe 本身）；
/// 2. Visual Studio 开发者命令提示符提供的 SDK 环境变量（`WindowsSdkVerBinPath` 等）；
/// 3. 标准安装目录 `%ProgramFiles(x86)%\Windows Kits\10\bin\<版本>\<架构>\rc.exe`
///    （多个版本时取版本号最高且该架构目录存在者）；
/// 4. `PATH` 中的 `rc.exe`。
fn find_rc_exe() -> Option<PathBuf> {
    // 1. 显式 RC 环境变量
    if let Some(rc) = env::var_os("RC") {
        let path = PathBuf::from(rc);
        if path.is_file() {
            return Some(path);
        }
    }

    // rc.exe 在 SDK 中的架构目录名与目标架构对应；资源格式与 CPU 无关，
    // 找不到目标架构时再依次尝试其它常见目录（x64 在 x64 主机上可直接运行）。
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let preferred = match target_arch.as_str() {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "x86",
        _ => "x64",
    };
    let mut arch_dirs: Vec<&str> = Vec::new();
    for arch in [preferred, "x64", "x86", "arm64"] {
        if !arch_dirs.contains(&arch) {
            arch_dirs.push(arch);
        }
    }

    // 2. SDK 环境变量
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(bin) = env::var_os("WindowsSdkVerBinPath") {
        // 形如 <sdk>\bin\<版本>\
        let bin = PathBuf::from(bin);
        for arch in &arch_dirs {
            candidates.push(bin.join(arch).join("rc.exe"));
        }
    }
    if let Some(bin) = env::var_os("WindowsSdkBinPath") {
        // 形如 <sdk>\bin\，配合 WindowsSDKVersion（形如 10.0.26100.0\）
        let bin = PathBuf::from(bin);
        if let Some(ver) = env::var_os("WindowsSDKVersion") {
            for arch in &arch_dirs {
                candidates.push(bin.join(&ver).join(arch).join("rc.exe"));
            }
        }
        for arch in &arch_dirs {
            candidates.push(bin.join(arch).join("rc.exe"));
        }
    }
    if let Some(sdk) = env::var_os("WindowsSdkDir") {
        let bin = PathBuf::from(sdk).join("bin");
        if let Some(ver) = env::var_os("WindowsSDKVersion") {
            for arch in &arch_dirs {
                candidates.push(bin.join(&ver).join(arch).join("rc.exe"));
            }
        }
        for arch in &arch_dirs {
            candidates.push(bin.join(arch).join("rc.exe"));
        }
    }
    for candidate in candidates {
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    // 3. 标准安装目录：先收集全部版本目录，再按版本号从高到低查找
    let mut roots: Vec<PathBuf> = Vec::new();
    for var in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(base) = env::var_os(var) {
            roots.push(PathBuf::from(&base).join("Windows Kits").join("10").join("bin"));
            roots.push(PathBuf::from(&base).join("Windows Kits").join("8.1").join("bin"));
        }
    }
    let mut version_dirs: Vec<(Vec<u32>, PathBuf)> = Vec::new();
    for root in &roots {
        // 旧版布局：bin\<arch>\rc.exe 直接存在
        for arch in &arch_dirs {
            let candidate = root.join(arch).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        // 10.x 布局：bin\<版本>\<arch>\rc.exe
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(version) = parse_version(&name) {
                version_dirs.push((version, dir));
            }
        }
    }
    version_dirs.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, dir) in version_dirs {
        for arch in &arch_dirs {
            let candidate = dir.join(arch).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    // 4. PATH 中兜底查找
    if let Some(paths) = env::var_os("PATH") {
        for dir in env::split_paths(&paths) {
            let candidate = dir.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// 把形如 `10.0.26100.0` 的目录名解析为数字版本号，用于挑选最高版本；
/// 不是纯数字点分格式时返回 `None`（跳过架构目录等）。
fn parse_version(name: &str) -> Option<Vec<u32>> {
    if name.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for piece in name.split('.') {
        if piece.is_empty() || !piece.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts.push(piece.parse::<u32>().ok()?);
    }
    Some(parts)
}
