use super::SettingControl;
use crate::library::{input, ui, util::wide};
use crate::{locale::tr, shared};
use std::{os::windows::ffi::OsStringExt, path::PathBuf};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Controls::Dialogs::{
    CommDlgExtendedError, GetOpenFileNameW, GetSaveFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST,
    OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDYES, MB_DEFBUTTON2, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_YESNO,
};

fn dialog(hwnd: HWND, text: &str, flags: u32) -> i32 {
    unsafe { MessageBoxW(hwnd, wide(text).as_ptr(), wide(tr("花笺")).as_ptr(), flags) }
}

fn pick_zip(hwnd: HWND, export: bool) -> Option<PathBuf> {
    let mut name = if export {
        wide(&format!(
            "floral-{}.zip",
            chrono::Local::now().format("%Y%m%d-%H%M%S")
        ))
    } else {
        Vec::new()
    };
    name.resize(32768, 0);
    let title = wide(if export {
        tr("导出数据")
    } else {
        tr("导入数据")
    });
    let filter = wide("Floral Note (*.zip)\0*.zip\0");
    let ext = wide("zip");
    let mut picker = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: filter.as_ptr(),
        nFilterIndex: 1,
        lpstrFile: name.as_mut_ptr(),
        nMaxFile: name.len() as u32,
        lpstrTitle: title.as_ptr(),
        lpstrDefExt: ext.as_ptr(),
        Flags: OFN_EXPLORER
            | OFN_NOCHANGEDIR
            | OFN_PATHMUSTEXIST
            | if export {
                OFN_OVERWRITEPROMPT
            } else {
                OFN_FILEMUSTEXIST
            },
        ..Default::default()
    };
    let chosen = unsafe {
        if export {
            GetSaveFileNameW(&mut picker)
        } else {
            GetOpenFileNameW(&mut picker)
        }
    };
    if chosen == 0 {
        let error = unsafe { CommDlgExtendedError() };
        if error != 0 {
            dialog(
                hwnd,
                &format!("{} ({error})", tr("无法打开文件选择窗口")),
                MB_OK | MB_ICONWARNING,
            );
        }
        return None;
    }
    let end = name.iter().position(|&v| v == 0)?;
    Some(std::ffi::OsString::from_wide(&name[..end]).into())
}

fn ready(hwnd: HWND) -> bool {
    let clean = input::with_state(hwnd, |st| ui::draft_count(st) == 0).unwrap_or(false)
        && !shared::registered_windows()
            .into_iter()
            .any(crate::pad::has_unsaved);
    if !clean {
        dialog(
            hwnd,
            tr("请先保存主窗、快记和磁贴中的修改，再导入或导出数据。"),
            MB_OK | MB_ICONWARNING,
        );
    }
    clean
}

pub fn run(hwnd: HWND, action: SettingControl) {
    let export = action == SettingControl::ExportData;
    if !ready(hwnd) {
        return;
    }
    let Some(path) = pick_zip(hwnd, export) else {
        return;
    };
    if !ready(hwnd) {
        return;
    }
    let store = shared::store();
    if export {
        match store.export_data(&path) {
            Ok(count) => {
                let message = tr("已导出 {} 条笔记、分类、图片和设置。").replace("{}", &count.to_string());
                dialog(
                    hwnd,
                    &format!("{message}\n\n{}", path.display()),
                    MB_OK | MB_ICONINFORMATION,
                );
            }
            Err(error) => {
                dialog(
                    hwnd,
                    &format!("{}\n\n{error}", tr("导出失败")),
                    MB_OK | MB_ICONWARNING,
                );
            }
        }
        return;
    }

    let import = match store.prepare_import(&path) {
        Ok(import) => import,
        Err(error) => {
            dialog(
                hwnd,
                &format!("{}\n\n{error}", tr("无法读取花笺备份，当前数据未更改。")),
                MB_OK | MB_ICONWARNING,
            );
            return;
        }
    };
    let message = tr("备份中有 {} 条笔记。导入将替换当前笔记库和偏好设置，不合并。花笺会先在数据目录备份当前库，导入后退出。是否继续？")
        .replace("{}", &import.count.to_string());
    if dialog(
        hwnd,
        &format!("{}\n\n{message}", path.display()),
        MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING,
    ) != IDYES
        || !ready(hwnd)
    {
        return;
    }
    match import.restore(store) {
        Ok(backup) => crate::host::finish_import(&format!(
            "{}\n\n{}",
            tr("导入完成。请重新打开花笺。导入前的备份保存在"),
            backup.display()
        )),
        Err(error) => {
            dialog(
                hwnd,
                &format!("{}\n\n{error}", tr("导入失败")),
                MB_OK | MB_ICONWARNING,
            );
        }
    }
}
