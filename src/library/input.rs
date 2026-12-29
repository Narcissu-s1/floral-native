//! 主窗输入处理：命中测试、鼠标/键盘事件与对应的命令动作。
//!
//! 所有动作都通过 `with_state` 短暂借用窗口状态，并在借用结束后调用 Win32 接口
//! （对话框、菜单、重绘），避免在 SendMessage/TrackPopupMenu 重入期间持有可变借用。

use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetWindowLongPtrW, GWLP_USERDATA,
};

use super::layout::Layout;
use super::model::{
    FormatAction, HoverId, MainState, SaveState, Selection, SidebarAction, ToolButton,
    ViewMode, WindowButton,
};
use super::ops::{self, DraftPolicy, ListRow};
use super::settings::{self, SettingControl};
use super::util::rect_contains;

/// 取得窗口关联的状态指针（必须在窗口存在期间调用）。
pub fn state_ptr(hwnd: HWND) -> *mut MainState {
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut MainState }
}

/// 安全地借用窗口状态执行闭包；窗口尚未绑定状态或状态为空时返回 None。
/// 闭包内不得再次调用 `with_state` 或任何会同步通知父窗的接口。
pub fn with_state<R>(hwnd: HWND, f: impl FnOnce(&mut MainState) -> R) -> Option<R> {
    let ptr = state_ptr(hwnd);
    if ptr.is_null() {
        return None;
    }
    let state = unsafe { &mut *ptr };
    Some(f(state))
}

/// 一次点击的命中结果（用于按下/悬停统一判断）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hit {
    Window(WindowButton),
    Toolbar(ToolButton),
    View(usize),
    SidebarAction(SidebarAction),
    ListCategory(String),
    ListNote(String),
    ListExternal(String),
    ListScrollbar,
    ListEmpty,
    CategoryMenu(usize),
    Format(usize),
    Setting(SettingControl),
    AboutClose,
    Editor,
    TitleArea,
    Caption,
    PromptOk,
    PromptCancel,
    PromptEdit,
    None,
}

/// 计算鼠标位置命中的目标（不依赖悬停状态，纯几何判断）。
pub fn hit_test(state: &MainState, layout: &Layout, x: i32, y: i32) -> Hit {
    let inside = |rc: &RECT| rect_contains(rc, x, y);
    // 内嵌输入浮层打开时，只响应浮层按钮
    if super::model::prompt_open() {
        let (outer, _) = super::paint::prompt_geometry(layout);
        let (ok, cancel) = super::paint::prompt_buttons(layout, &outer);
        let (_, edit) = super::paint::prompt_geometry(layout);
        if inside(&edit) {
            return Hit::PromptEdit;
        }
        if inside(&ok) {
            return Hit::PromptOk;
        }
        if inside(&cancel) {
            return Hit::PromptCancel;
        }
        return Hit::None;
    }
    if state.settings_open && inside(&layout.drawer) {
        return settings::hit_test(layout, state, x, y).map(Hit::Setting).unwrap_or(Hit::None);
    }
    if state.about_open {
        if inside(&layout.btn_close) {
            return Hit::Window(WindowButton::Close);
        }
        return Hit::AboutClose;
    }
    // 标题栏
    if inside(&layout.btn_close) {
        return Hit::Window(WindowButton::Close);
    }
    if inside(&layout.btn_maximize) {
        return Hit::Window(WindowButton::Maximize);
    }
    if inside(&layout.btn_minimize) {
        return Hit::Window(WindowButton::Minimize);
    }
    if inside(&layout.btn_settings) {
        return Hit::Window(WindowButton::Settings);
    }
    if inside(&layout.btn_quicknote) {
        return Hit::Window(WindowButton::QuickNote);
    }
    if inside(&layout.titlebar) {
        return Hit::Caption;
    }
    // 侧栏
    if state.sidebar_visible && x < layout.sidebar.right {
        if inside(&layout.act_new_note) {
            return Hit::SidebarAction(SidebarAction::NewNote);
        }
        if inside(&layout.act_import) {
            return Hit::SidebarAction(SidebarAction::ImportMarkdown);
        }
        if inside(&layout.list) {
            let rows = ops::build_rows(state);
            let boxes = super::paint::row_boxes(&rows, layout.scale);
            let ry = y - layout.list.top + state.list_scroll;
            for (i, row) in rows.iter().enumerate() {
                let (top, h) = boxes[i];
                if ry >= top && ry < top + h {
                    return match row {
                        ListRow::Category { name, .. } => Hit::ListCategory(name.clone()),
                        ListRow::External { index } => Hit::ListExternal(state.external_files[*index].id()),
                        ListRow::Note { index } => Hit::ListNote(state.notes[*index].id.clone()),
                    };
                }
            }
            // 滚动条命中
            if state.list_max_scroll > 0 && x >= layout.list_inner_right - layout.px(12.0) {
                return Hit::ListScrollbar;
            }
            // 外部文件（列表顶部或底部追加区不可见；在空列表时显示）
            return Hit::ListEmpty;
        }
        return Hit::None;
    }
    // 右侧主区域
    if x >= layout.main.left {
        if inside(&layout.btn_sidebar_toggle) {
            return Hit::Toolbar(ToolButton::SidebarToggle);
        }
        if !matches!(state.selection, Selection::None) && inside(&layout.btn_pin) {
            return Hit::Toolbar(ToolButton::Pin);
        }
        if !matches!(state.selection, Selection::None) && inside(&layout.btn_save) {
            return Hit::Toolbar(ToolButton::Save);
        }
        if !matches!(state.selection, Selection::None) && inside(&layout.btn_delete) {
            return Hit::Toolbar(ToolButton::Delete);
        }
        for i in 0..3 {
            if inside(&layout.view_segments[i]) {
                return Hit::View(i);
            }
        }
        if matches!(state.selection, Selection::None) { return Hit::None; }
        if state.view_mode != ViewMode::Preview {
            for (i, rc) in layout.format_buttons.iter().enumerate() {
                if inside(rc) {
                    return Hit::Format(i);
                }
            }
        }
        if inside(&layout.body_edit) || inside(&layout.editor) {
            return Hit::Editor;
        }
        if inside(&layout.title_edit) {
            return Hit::TitleArea;
        }
        if inside(&layout.preview) {
            return Hit::Editor;
        }
        return Hit::None;
    }
    Hit::None
}

/// 鼠标移动：更新悬停高亮与坐标，必要时重绘。
pub fn on_mouse_move(hwnd: HWND, x: i32, y: i32) {
    // 输入浮层打开时不更新悬停状态（浮层按钮无需高亮）
    if with_state(hwnd, |st| st.prompt).unwrap_or(false) || super::model::prompt_open() {
        return;
    }
    let mut changed = false;
    with_state(hwnd, |st| {
        let old_mouse = (st.mouse_x,st.mouse_y);
        st.mouse_x = x;
        st.mouse_y = y;
        if st.dragging_scrollbar {
            // 拖动列表滚动条：按位移比例更新滚动偏移
            let track = (st.list_rect.bottom - st.list_rect.top).max(1);
            let content = st.list_content_height.max(1);
            let max_scroll = st.list_max_scroll.max(0);
            let dy = y - st.drag_start_y;
            let thumb = ((track as f64 / content as f64) * track as f64).clamp(20.0, track as f64);
            let travel = (track as f64 - thumb).max(1.0);
            let delta = (dy as f64 / travel * max_scroll as f64) as i32;
            st.list_scroll = (st.drag_start_scroll + delta).clamp(0, max_scroll);
            changed = true;
            return;
        }
        let (w, h) = client_size(hwnd);
        let layout = Layout::compute(st, w, h);
        let hit = hit_test(st, &layout, x, y);
        let new_hover = hover_of(st, &hit);
        // 这几个图标没有单独的 HoverId，进入或离开时也需刷新悬停颜色。
        if [&layout.btn_undo,&layout.btn_redo,&layout.btn_about].iter().any(|rc| {
            rect_contains(rc,x,y) != rect_contains(rc,old_mouse.0,old_mouse.1)
        }) {changed = true;}
        let control = if let Hit::Setting(c) = hit { Some(c) } else { None };
        if st.settings_ui.hover != control {
            st.settings_ui.hover = control;
            changed = true;
        }
        if new_hover != st.hover {
            st.hover = new_hover;
            changed = true;
        }
    });
    if changed {
        super::ui::invalidate(hwnd);
    }
}

/// 把命中结果转成悬停标识（列表项需要按 ID 反查行下标）。
fn hover_of(state: &MainState, hit: &Hit) -> HoverId {
    match hit {
        Hit::Window(b) => HoverId::WindowButton(*b),
        Hit::Toolbar(t) => HoverId::Toolbar(*t),
        Hit::View(i) => HoverId::ViewSegment(*i),
        Hit::Format(i) => HoverId::FormatButton(*i),
        Hit::SidebarAction(a) => HoverId::SidebarAction(*a),
        Hit::ListNote(id) => {
            // 悬停高亮按列表行下标记录
            let rows = ops::build_rows(state);
            let idx = rows.iter().position(|r| matches!(r, ListRow::Note { index } if &state.notes[*index].id == id));
            match idx {
                Some(i) => HoverId::ListItem(i),
                None => HoverId::None,
            }
        }
        _ => HoverId::None,
    }
}

/// 鼠标左键按下：根据命中执行动作。
pub fn on_lbutton_down(hwnd: HWND, x: i32, y: i32) {
    let hit = with_state(hwnd, |st| {
        let (w, h) = client_size(hwnd);
        let layout = Layout::compute(st, w, h);
        hit_test(st, &layout, x, y)
    })
    .unwrap_or(Hit::None);
    match hit {
        Hit::Window(WindowButton::QuickNote) => {
            super::ui::open_quick_note(hwnd);
        }
        Hit::Window(WindowButton::Settings) => {
            let opened = with_state(hwnd, |st| {
                if st.settings_open {
                    settings::close(st);
                    false
                } else {
                    settings::open(st);
                    true
                }
            });
            if opened == Some(true) { unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus(hwnd); } }
            super::ui::after_mode_change(hwnd, opened.unwrap_or(false));
        }
        Hit::Window(WindowButton::Minimize) => unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
                hwnd,
                windows_sys::Win32::UI::WindowsAndMessaging::SW_MINIMIZE,
            );
        },
        Hit::Window(WindowButton::Maximize) => unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
                hwnd,
                if with_state(hwnd, |s| s.maximized).unwrap_or(false) {
                    windows_sys::Win32::UI::WindowsAndMessaging::SW_RESTORE
                } else {
                    windows_sys::Win32::UI::WindowsAndMessaging::SW_MAXIMIZE
                },
            );
        },
        Hit::Window(WindowButton::Close) => {
            if with_state(hwnd, |s| s.settings_open || s.about_open).unwrap_or(false) {
                with_state(hwnd, |st| {
                    settings::close(st);
                    st.about_open = false;
                });
                super::ui::after_mode_change(hwnd, true);
            } else {
                super::ui::on_close_button(hwnd);
            }
        }
        Hit::Toolbar(ToolButton::SidebarToggle) => {
            with_state(hwnd, |st| st.sidebar_visible = !st.sidebar_visible);
            super::ui::relayout(hwnd);
        }
        Hit::Toolbar(ToolButton::Pin) => super::ui::toggle_pin(hwnd),
        Hit::Toolbar(ToolButton::Save) => {
            super::ui::save_now(hwnd, true);
        }
        Hit::Toolbar(ToolButton::Delete) => {
            let id = with_state(hwnd, |st| match &st.selection {
                Selection::Note(id) => Some(id.clone()),
                _ => None,
            })
            .flatten();
            if let Some(id) = id {
                confirm_delete_note(hwnd, &id);
            } else {
                // 选中外部文件时“删除”视为从列表移除（不删除磁盘文件）
                let ext = with_state(hwnd, |st| match &st.selection {
                    Selection::External(id) => Some(id.clone()),
                    _ => None,
                })
                .flatten();
                if let Some(id) = ext {
                    // 未保存的本地编辑（Dirty/Error）：明确询问 保存后移出 / 主动放弃 / 取消
                    let dirty = with_state(hwnd, |st| ops::has_unsaved_edits(st)).unwrap_or(false);
                    if dirty {
                        match ask_external_remove(hwnd) {
                            ExternalRemoveChoice::Save => {
                                // 保存失败（含磁盘被外部修改/文件缺失）必须中止，绝不静默覆盖
                                if super::ui::save_now(hwnd, false) {
                                    with_state(hwnd, |st| ops::remove_external(st, &id));
                                    super::ui::after_note_change(hwnd);
                                }
                            }
                            ExternalRemoveChoice::Discard => {
                                with_state(hwnd, |st| {
                                    // 用户主动放弃：先清掉该外部文件挂起的草稿，再移出列表
                                    st.pending_drafts
                                        .retain(|d| d.selection != Selection::External(id.clone()));
                                    ops::remove_external(st, &id);
                                });
                                super::ui::after_note_change(hwnd);
                            }
                            ExternalRemoveChoice::Cancel => {
                                // 取消：留在原处，未保存内容与草稿保持不变
                            }
                        }
                    } else {
                        // 当前没有未保存编辑：沿用简单确认
                        let msg = "从列表中移除该外部文件？\n不会删除磁盘上的原文件。";
                        if confirm(hwnd, msg) {
                            with_state(hwnd, |st| ops::remove_external(st, &id));
                            super::ui::after_note_change(hwnd);
                        }
                    }
                }
            }
        }
        Hit::View(i) => {
            with_state(hwnd, |st| {
                st.view_mode = [ViewMode::Edit, ViewMode::Split, ViewMode::Preview][i.min(2)];
                st.preview_dirty = true;
            });
            super::ui::relayout(hwnd);
        }
        Hit::SidebarAction(SidebarAction::NewNote) => {
            if super::ui::leave_current(hwnd, DraftPolicy::Auto) {
                with_state(hwnd, |st| {
                    let _ = ops::create_note(st);
                });
                super::ui::after_note_change(hwnd);
            }
        }
        Hit::SidebarAction(SidebarAction::ImportMarkdown) => {
            import_markdown_dialog(hwnd);
        }
        Hit::SidebarAction(SidebarAction::ClearSearch) => {
            let search = with_state(hwnd, |st| st.search_hwnd).unwrap_or(std::ptr::null_mut());
            super::richedit::set_text(search, "");
            with_state(hwnd, |st| {
                st.filter.clear();
                st.list_scroll = 0;
            });
            super::ui::relayout(hwnd);
        }
        Hit::SidebarAction(SidebarAction::DeleteCategory(index)) => {
            let name = with_state(hwnd, |st| st.categories.get(index).cloned()).flatten();
            if let Some(name) = name {
                on_category_menu_command(hwnd, &name, CMD_CAT_DELETE);
            }
        }
        Hit::ListCategory(name) => {
            with_state(hwnd, |st| {
                if !st.collapsed.remove(&name) {
                    st.collapsed.insert(name);
                }
            });
            super::ui::invalidate(hwnd);
        }
        Hit::ListNote(id) => {
            super::ui::select_note_with_draft(hwnd, &id);
        }
        Hit::ListExternal(id) => {
            super::ui::select_external_with_draft(hwnd, &id);
        }
        Hit::ListScrollbar => {
            let (scroll, max) = with_state(hwnd, |st| {
                st.dragging_scrollbar = true;
                st.drag_start_y = y;
                st.drag_start_scroll = st.list_scroll;
                (st.list_scroll, st.list_max_scroll)
            })
            .unwrap_or((0, 0));
            let _ = (scroll, max);
        }
        Hit::Format(i) => {
            super::ui::apply_format_action(hwnd, super::model::FORMAT_BUTTONS[i.min(9)]);
        }
        Hit::Setting(c) => match c {
            SettingControl::Close => {
                with_state(hwnd, settings::close);
                super::ui::after_mode_change(hwnd, true);
            }
            SettingControl::ExportData | SettingControl::ImportData => {
                settings::transfer::run(hwnd, c);
            }
            SettingControl::ChooseDataDir => {
                with_state(hwnd, settings::choose_data_dir);
                super::ui::after_mode_change(hwnd, false);
            }
            other => {
                let close_after = {
                    let mut state_actions = None;
                    with_state(hwnd, |st| {
                        settings::toggle(st, other);
                        if other == SettingControl::Close {
                            state_actions = Some(());
                        }
                    });
                    state_actions.is_some()
                };
                if close_after {
                    super::ui::after_mode_change(hwnd, true);
                } else {
                    super::ui::apply_settings_changes(hwnd);
                }
            }
        },
        Hit::AboutClose => {
            with_state(hwnd, |st| st.about_open = false);
            super::ui::after_mode_change(hwnd, true);
        }
        Hit::Caption => {
            // 标题栏空白区：双击切换最大化，单击按住拖动窗口
            let now = std::time::Instant::now();
            let dbl = with_state(hwnd, |st| {
                let is_dbl = st
                    .last_caption_click
                    .map(|t| now.duration_since(t).as_millis() < 400)
                    .unwrap_or(false);
                st.last_caption_click = Some(now);
                is_dbl
            })
            .unwrap_or(false);
            if dbl {
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
                        hwnd,
                        if with_state(hwnd, |s| s.maximized).unwrap_or(false) {
                            windows_sys::Win32::UI::WindowsAndMessaging::SW_RESTORE
                        } else {
                            windows_sys::Win32::UI::WindowsAndMessaging::SW_MAXIMIZE
                        },
                    );
                }
            } else {
                unsafe {
                    ReleaseCapture();
                    windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW(
                        hwnd,
                        windows_sys::Win32::UI::WindowsAndMessaging::WM_NCLBUTTONDOWN,
                        windows_sys::Win32::UI::WindowsAndMessaging::HTCAPTION as usize,
                        0,
                    );
                }
            }
        }
        Hit::PromptOk | Hit::PromptCancel => {
            // 输入浮层的按钮点击：读取输入框内容并结束模态等待
            let confirm = hit == Hit::PromptOk;
            let prompt_edit = super::model::prompt_edit_child(hwnd);
            let value = prompt_edit.map(super::richedit::get_text).unwrap_or_default();
            super::ui::finish_prompt(hwnd, confirm, value);
        }
        Hit::None | Hit::ListEmpty | Hit::Editor | Hit::TitleArea | Hit::CategoryMenu(_)
        | Hit::PromptEdit => {
            // 点击正文/标题区域交给子控件处理，不在此处做修改
        }
    }
}

/// 鼠标左键抬起：结束滚动条拖动。
pub fn on_lbutton_up(hwnd: HWND) {
    let was_drag = with_state(hwnd, |st| {
        let d = st.dragging_scrollbar;
        st.dragging_scrollbar = false;
        d
    })
    .unwrap_or(false);
    if was_drag {
        super::ui::invalidate(hwnd);
    }
}

/// 鼠标滚轮：滚动列表或转发给正文/预览。
pub fn on_mouse_wheel(hwnd: HWND, x: i32, y: i32, delta: i32) {
    if with_state(hwnd, |st| st.prompt).unwrap_or(false) || super::model::prompt_open() {
        return;
    }
    // 设置面板打开时：滚轮只滚动设置内容区（标题与关闭按钮固定），
    // 命中测试与绘制共用 settings_ui.scroll，滚动后重绘即可保持一致
    let settings_scrolled = with_state(hwnd, |st| {
        let (w, h) = client_size(hwnd);
        if st.settings_open && rect_contains(&Layout::compute(st, w, h).drawer, x, y) {
            let _ = settings::scroll_by(st, delta);
            true
        } else {
            false
        }
    })
    .unwrap_or(false);
    if settings_scrolled {
        super::ui::invalidate(hwnd);
        return;
    }
    let on_list = with_state(hwnd, |st| {
        let (w, h) = client_size(hwnd);
        let layout = Layout::compute(st, w, h);
        if st.sidebar_visible && x < layout.sidebar.right && rect_contains(&layout.list, x, y) {
            let step = layout.px(48.0);
            let steps = -delta / 120;
            st.list_scroll = (st.list_scroll + steps * step).clamp(0, st.list_max_scroll.max(0));
            true
        } else {
            false
        }
    })
    .unwrap_or(false);
    if on_list {
        super::ui::invalidate(hwnd);
        return;
    }
    // 正文与预览：焦点在正文时由 RichEdit 自行处理；预览自行处理滚轮
    // 若焦点不在子控件上，把滚轮转给正文
    let body = with_state(hwnd, |st| st.body_hwnd).unwrap_or(std::ptr::null_mut());
    if !body.is_null() && with_state(hwnd, |st| st.view_mode != ViewMode::Preview).unwrap_or(false) {
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW(
                body,
                windows_sys::Win32::UI::WindowsAndMessaging::WM_MOUSEWHEEL,
                ((delta as isize) << 16) as usize,
                0,
            );
        }
    }
}

/// 右键：笔记列表项弹出上下文菜单；分类标题弹出分类菜单。
pub fn on_rbutton_up(hwnd: HWND, x: i32, y: i32) {
    if super::model::prompt_open() {
        return;
    }
    let hit = with_state(hwnd, |st| {
        let (w, h) = client_size(hwnd);
        let layout = Layout::compute(st, w, h);
        hit_test(st, &layout, x, y)
    })
    .unwrap_or(Hit::None);
    match hit {
        Hit::ListNote(id) => super::ui::show_note_menu(hwnd, &id),
        Hit::ListCategory(name) => super::ui::show_category_menu(hwnd, &name),
        _ => {}
    }
}

/// 菜单命令编号（笔记上下文菜单）。
pub const CMD_NOTE_OPEN: usize = 1;
pub const CMD_NOTE_EXPORT: usize = 2;
pub const CMD_NOTE_MOVE: usize = 3;
pub const CMD_NOTE_PIN: usize = 4;
pub const CMD_NOTE_DELETE: usize = 5;
pub const CMD_NOTE_CLEAN_IMAGES: usize = 6;
/// 分类菜单命令偏移：移动目标列表用 1000+序号；分类操作各固定编号。
pub const CMD_CAT_MOVE_BASE: usize = 1000;
pub const CMD_CAT_RENAME: usize = 10;
pub const CMD_CAT_NEW: usize = 11;
pub const CMD_CAT_DELETE: usize = 12;

/// 处理笔记菜单返回的命令。
pub fn on_note_menu_command(hwnd: HWND, note_id: &str, cmd: usize, categories: &[String]) {
    match cmd {
        CMD_NOTE_OPEN => super::ui::select_note_with_draft(hwnd, note_id),
        CMD_NOTE_EXPORT => export_dialog(hwnd, note_id),
        CMD_NOTE_PIN => super::ui::pin_note(hwnd, note_id),
        CMD_NOTE_CLEAN_IMAGES => {
            if matches!(with_state(hwnd, |st| st.selection.clone()), Some(Selection::Note(sel)) if sel == note_id) {
                // 暂停条件：主窗有未保存编辑、存在挂起草稿、或仍有其他便签/磁贴窗口打开。
                // 任一成立都提示暂停，不做清理（存储层另会保护已保存正文引用的图片）。
                let (unsaved, has_pending) = with_state(hwnd, |st| {
                    (ops::has_unsaved_edits(st), !st.pending_drafts.is_empty())
                })
                .unwrap_or((false, false));
                let other_windows = crate::shared::registered_windows()
                    .into_iter()
                    .any(|w| w != hwnd && unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsWindow(w) } != 0);
                if unsaved || has_pending || other_windows {
                    let msg = "已暂停清理图片：\n当前存在未保存的修改、挂起的草稿，或还有便签/磁贴窗口正在打开。\n请先保存内容并关闭相关窗口后再试。";
                    notify_paused(hwnd, msg);
                } else {
                    let msg = "确认清理该笔记未使用的图片？\n未被正文引用的图片会被移入回收站。";
                    if confirm(hwnd, msg) {
                        with_state(hwnd, |st| ops::clean_unused_images(st));
                        super::ui::after_note_change(hwnd);
                    }
                }
            }
        }
        CMD_NOTE_DELETE => confirm_delete_note(hwnd, note_id),
        c if c >= CMD_CAT_MOVE_BASE => {
            // 目标分类名由 ui::show_note_menu 生成：空串代表“未分类”，其余为分类名
            let target_name = categories
                .get(c - CMD_CAT_MOVE_BASE)
                .map(|s| s.strip_prefix('\0').unwrap_or(s).to_string())
                .unwrap_or_default();
            with_state(hwnd, |st| {
                ops::move_note(st, note_id, &target_name);
            });
            super::ui::after_note_change(hwnd);
        }
        _ => {}
    }
}

/// 处理分类菜单返回的命令。
pub fn on_category_menu_command(hwnd: HWND, category: &str, cmd: usize) {
    match cmd {
        CMD_CAT_NEW => {
            if let Some(name) = prompt_text(hwnd, "新建分类", "输入分类名…", "") {
                with_state(hwnd, |st| {
                    ops::create_category(st, &name);
                });
                super::ui::after_note_change(hwnd);
            }
        }
        CMD_CAT_RENAME => {
            if let Some(name) = prompt_text(hwnd, "重命名分类", "新的分类名…", category) {
                with_state(hwnd, |st| {
                    ops::rename_category(st, category, &name);
                });
                super::ui::after_note_change(hwnd);
            }
        }
        CMD_CAT_DELETE => {
            let msg = format!("确认删除「{category}」？\n分类中的笔记会移回「未分类」，不会丢失。");
            if confirm(hwnd, &msg) {
                with_state(hwnd, |st| {
                    ops::delete_category(st, category);
                });
                super::ui::after_note_change(hwnd);
            }
        }
        _ => {}
    }
}

/// 删除笔记前的确认（若当前正在编辑该笔记且为外部文件则不适用）。
fn confirm_delete_note(hwnd: HWND, id: &str) {
    let title = with_state(hwnd, |st| {
        st.notes.iter().find(|n| n.id == id).map(|n| n.title.clone())
    })
    .flatten()
    .unwrap_or_default();
    let name = if title.is_empty() { "「无标题笔记」".to_string() } else { format!("「{title}」") };
    let msg = format!("确认删除{name}？\n笔记将移入系统回收站，插图会被清理。");
    if confirm(hwnd, &msg) {
        with_state(hwnd, |st| {
            if matches!(&st.selection, Selection::Note(sel) if sel == id) {
                // 正在编辑的笔记被删除：允许继续输入则不再阻止
                st.allow_close = true;
            }
            ops::delete_note(st, id);
        });
        super::ui::after_note_change(hwnd);
    }
}

/// 弹出“导入 Markdown”系统文件对话框，选择后导入。
pub fn import_markdown_dialog(hwnd: HWND) {
    let Some(path) = open_file_dialog(hwnd) else { return };
    if !super::ui::leave_current(hwnd, DraftPolicy::Auto) {
        return;
    }
    with_state(hwnd, |st| {
        ops::import_markdown(st, &path);
    });
    super::ui::after_note_change(hwnd);
}

/// 弹出“导出 Markdown”系统保存对话框，选择后导出指定笔记。
pub fn export_dialog(hwnd: HWND, note_id: &str) {
    let default_name = with_state(hwnd, |st| {
        st.notes.iter().find(|n| n.id == note_id).map(|n| n.title.clone())
    })
    .flatten()
    .unwrap_or_else(|| "未命名".to_string());
    let safe: String = default_name.chars().map(|c| if "\\/:*?\"<>|".contains(c) { '_' } else { c }).collect();
    let Some(path) = save_file_dialog(hwnd, &format!("{safe}.md")) else { return };
    with_state(hwnd, |st| {
        // 若导出的是当前笔记且有未保存修改，先尝试保存以导出最新内容
        if matches!(&st.selection, Selection::Note(id) if id == note_id) && st.save_state == SaveState::Dirty {
            let _ = ops::save_current(st, false);
        }
        ops::export_markdown(st, note_id, &path);
    });
    super::ui::after_note_change(hwnd);
}

/// 弹出保存文件对话框；文件名默认内容由调用方提供。返回 None 表示取消。
fn save_file_dialog(owner: HWND, default_name: &str) -> Option<PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetSaveFileNameW, CommDlgExtendedError, OPENFILENAMEW, OFN_EXPLORER, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST,
    };
    let _ = CommDlgExtendedError;
    let mut file: Vec<u16> = default_name.encode_utf16().chain(std::iter::once(0)).collect();
    file.resize(260, 0);
    let filter: Vec<u16> = "Markdown 文件 (*.md)\0*.md\0所有文件 (*.*)\0*.*\0\0".encode_utf16().collect();
    let title: Vec<u16> = "导出 Markdown".encode_utf16().chain(std::iter::once(0)).collect();
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = owner;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.nFilterIndex = 1;
    ofn.lpstrFile = file.as_mut_ptr();
    ofn.nMaxFile = file.len() as u32;
    ofn.lpstrTitle = title.as_ptr();
    ofn.lpstrDefExt = "md\0".as_ptr() as *const u16;
    ofn.Flags = OFN_EXPLORER | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST;
    let ok = unsafe { GetSaveFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let len = file.iter().position(|c| *c == 0).unwrap_or(file.len());
    Some(PathBuf::from(String::from_utf16_lossy(&file[..len])))
}

/// 弹出打开文件对话框（Markdown/文本），返回所选路径。
fn open_file_dialog(owner: HWND) -> Option<PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OPENFILENAMEW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_PATHMUSTEXIST,
    };
    let mut file = vec![0u16; 260];
    let filter: Vec<u16> = "Markdown 文件 (*.md;*.markdown;*.txt)\0*.md;*.markdown;*.txt\0所有文件 (*.*)\0*.*\0\0".encode_utf16().collect();
    let title: Vec<u16> = "导入 Markdown".encode_utf16().chain(std::iter::once(0)).collect();
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = owner;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.nFilterIndex = 1;
    ofn.lpstrFile = file.as_mut_ptr();
    ofn.nMaxFile = file.len() as u32;
    ofn.lpstrTitle = title.as_ptr();
    ofn.Flags = OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST;
    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let len = file.iter().position(|c| *c == 0).unwrap_or(file.len());
    Some(PathBuf::from(String::from_utf16_lossy(&file[..len])))
}

/// 单行文本输入框（用于新建/重命名分类）。
/// 由 ui::inline_prompt 在主窗内弹出轻量模态输入浮层并同步等待结果。
fn prompt_text(owner: HWND, title: &str, prompt: &str, initial: &str) -> Option<String> {
    super::ui::inline_prompt(owner, title, prompt, initial)
}

/// 确认对话框（是/否）。
fn confirm(owner: HWND, message: &str) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONQUESTION, MB_OKCANCEL, IDOK};
    let text: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
    let cap: Vec<u16> = "花笺".encode_utf16().chain(std::iter::once(0)).collect();
    let r = unsafe { MessageBoxW(owner, text.as_ptr(), cap.as_ptr(), MB_OKCANCEL | MB_ICONQUESTION) };
    r == IDOK
}

/// 移出有未保存编辑的外部文件时的三选一结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExternalRemoveChoice {
    /// 是：先保存成功后移出
    Save,
    /// 否：主动放弃未保存内容后移出
    Discard,
    /// 取消（默认按钮）：留在原处
    Cancel,
}

/// 询问“是/否/取消”并默认“取消”：是=保存后移出，否=主动放弃，取消=留在原处。
fn ask_external_remove(owner: HWND) -> ExternalRemoveChoice {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_DEFBUTTON3, MB_ICONWARNING, MB_YESNOCANCEL, IDCANCEL, IDNO, IDYES,
    };
    let message = "该外部文件有尚未保存的修改。\n\
        选择「是」：先保存到磁盘，成功后从列表移出；\n\
        选择「否」：放弃未保存的修改并从列表移出；\n\
        选择「取消」：留在原处（默认）。";
    let text: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
    let cap: Vec<u16> = "花笺".encode_utf16().chain(std::iter::once(0)).collect();
    // MB_DEFBUTTON3 使默认按钮落在第三个按钮“取消”上，回车不会误丢稿
    let r = unsafe {
        MessageBoxW(owner, text.as_ptr(), cap.as_ptr(), MB_YESNOCANCEL | MB_ICONWARNING | MB_DEFBUTTON3)
    };
    match r {
        IDYES => ExternalRemoveChoice::Save,
        IDNO => ExternalRemoveChoice::Discard,
        IDCANCEL | _ => ExternalRemoveChoice::Cancel,
    }
}

/// 暂停提示：用警告图标的消息框告知用户为何没有执行清理。
fn notify_paused(owner: HWND, message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_OK};
    let text: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
    let cap: Vec<u16> = "花笺".encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        MessageBoxW(owner, text.as_ptr(), cap.as_ptr(), MB_OK | MB_ICONWARNING);
    }
}

/// 键盘：主窗快捷键（录制快捷键、Esc、Ctrl+S/N/B/I 等）。
pub fn on_keydown(hwnd: HWND, vk: u32, ctrl: bool, shift: bool) -> bool {
    if super::model::prompt_open() {
        return false;
    }
    let (settings_recording, settings_open, about_open) = with_state(hwnd, |st| {
        (st.settings_ui.recording, st.settings_open, st.about_open)
    })
    .unwrap_or((false, false, false));
    if settings_recording {
        with_state(hwnd, |st| {
            settings::record_key(st, vk);
        });
        super::ui::apply_settings_changes(hwnd);
        return true;
    }
    if settings_open || about_open {
        if vk == 0x1B {
            with_state(hwnd, |st| {
                if st.settings_ui.picker.is_some() {
                    settings::toggle(st, SettingControl::FontBack);
                } else {
                    settings::close(st);
                    st.about_open = false;
                }
            });
            super::ui::after_mode_change(hwnd, true);
            return true;
        }
        return false;
    }
    if vk == 0x1B {
        // Esc 关闭任何浮层（提示条/录制状态）
        with_state(hwnd, |st| st.toast = None);
        super::ui::invalidate(hwnd);
        return false;
    }
    if ctrl {
        match vk {
            0x53 => {
                // Ctrl+S：手动保存
                super::ui::save_now(hwnd, true);
                return true;
            }
            0x4E => {
                // Ctrl+N：新建笔记
                if super::ui::leave_current(hwnd, DraftPolicy::Auto) {
                    with_state(hwnd, |st| {
                        let _ = ops::create_note(st);
                    });
                    super::ui::after_note_change(hwnd);
                }
                return true;
            }
            0x46 => {
                // Ctrl+F：聚焦搜索并全选已有内容
                let need_relayout = with_state(hwnd, |st| {
                    if !st.sidebar_visible {
                        st.sidebar_visible = true;
                        st.pending_focus_search = true;
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
                if need_relayout {
                    super::ui::relayout(hwnd);
                } else {
                    let search = with_state(hwnd, |st| st.search_hwnd).unwrap_or(std::ptr::null_mut());
                    if !search.is_null() {
                        let len = super::richedit::get_text(search).encode_utf16().count();
                        super::richedit::set_sel(search, 0, len, false);
                        super::richedit::focus(search);
                    }
                }
                return true;
            }
            0x42 => {
                // Ctrl+B：粗体
                super::ui::apply_format_action(hwnd, FormatAction::Bold);
                return true;
            }
            0x49 => {
                // Ctrl+I：斜体
                super::ui::apply_format_action(hwnd, FormatAction::Italic);
                return true;
            }
            0x50 if shift => {
                super::ui::open_settings(hwnd);
                return true;
            }
            _ => {}
        }
    }
    false
}

/// 读取客户区尺寸。
pub fn client_size(hwnd: HWND) -> (i32, i32) {
    unsafe {
        let mut rc = std::mem::zeroed();
        windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);
        (rc.right - rc.left, rc.bottom - rc.top)
    }
}

/// 把窗口类名转宽字符（供 ui 使用）。
pub fn wide(text: &str) -> Vec<u16> {
    super::util::wide(text)
}

/// 供 ui 检查某条路径是否可作为外部文件打开。
pub fn is_external_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("md") | Some("markdown") | Some("txt")
    )
}
