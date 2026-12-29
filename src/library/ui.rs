//! 主窗运行时：子控件初始化与同步、刷新、定时器、跨窗消息与交互动作。
//!
//! 约定：所有 `SetWindowPos / SetWindowText / ShowWindow / SetFocus / PostMessage`
//! 等可能触发重入的 Win32 调用都放在 `with_state` 闭包之外执行。

use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::InvalidateRect;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, KillTimer, MoveWindow, PostMessageW,
    SetTimer, SetWindowPos, SetWindowTextW, ShowWindow, TrackPopupMenu, TPM_NONOTIFY,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE, SW_SHOWNA,
};

use super::input::with_state;
use super::layout::Layout;
use super::model::{
    FormatAction, MainState, SaveState, Selection, ViewMode, TIMER_AUTOSAVE,
    TIMER_EXTERNAL_POLL, TIMER_PREVIEW, TIMER_TOAST,
};
use super::ops::{self, DraftPolicy, SaveOutcome};
use super::richedit;
use super::settings;
use super::util::{byte_to_utf16, utf16_to_byte};

/// 请求重绘整个客户区。
pub fn invalidate(hwnd: HWND) {
    unsafe {
        InvalidateRect(hwnd, std::ptr::null(), 0);
    }
}

/// 点击窗口关闭按钮：走与系统关闭一致的 WM_CLOSE 路径。
pub fn on_close_button(hwnd: HWND) {
    unsafe {
        PostMessageW(hwnd, windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE, 0, 0);
    }
}

/// 打开设置面板。
pub fn open_settings(hwnd: HWND) {
    with_state(hwnd, settings::open);
    after_mode_change(hwnd, true);
}

/// 设置/面板开关后：同步子控件显隐、重排并重绘。
pub fn after_mode_change(hwnd: HWND, _opened: bool) {
    relayout(hwnd);
}

/// 设置被修改后：应用新配置到主窗（主题、字号、视图模式、预览开关）。
pub fn apply_settings_changes(hwnd: HWND) {
    relayout(hwnd);
}

/// 子控件尺寸、字体、文本与可见性同步所需的快照（避免借用跨 Win32 调用）。
struct Plan {
    dpi: u32,
    view: ViewMode,
    is_dark: bool,
    font_size: u32,
    render_html: bool,
    body_hwnd: HWND,
    title_hwnd: HWND,
    search_hwnd: HWND,
    preview_hwnd: HWND,
    show_font_picker: bool,
    title: String,
    content: String,
    has_doc: bool,
    preview_dirty: bool,
    base_dir: std::path::PathBuf,
    pending_focus_search: bool,
    panel: bool,
    prompt: bool,
    ink: u32,
    faint: u32,
}

/// 重新计算布局并同步所有子控件位置与绘制参数。
pub fn relayout(hwnd: HWND) {
    let (w, h) = super::input::client_size(hwnd);
    let mut needs_toast = false;
    let mut needs_external = false;
    let mut stop_external = false;
    let plan = with_state(hwnd, |st| {
        let layout = Layout::compute(st, w, h);
        // 记录列表几何，供滚轮与滚动条命中使用
        let rows = ops::build_rows(st);
        let content_h = super::paint::list_content_height(&rows, layout.scale);
        let view_h = (layout.list.bottom - layout.list.top).max(0);
        st.list_rect = layout.list;
        st.list_content_height = content_h;
        st.list_max_scroll = (content_h - view_h).max(0);
        st.list_scroll = st.list_scroll.clamp(0, st.list_max_scroll);
        let panel = st.about_open;
        let pending = st.pending_focus_search;
        st.pending_focus_search = false;
        // 记录提示条与外部文件计时器需要启动的状态（Win32 调用在借用之外）
        needs_toast = st.toast.is_some() && !st.toast_timer_armed;
        if needs_toast {
            st.toast_timer_armed = true;
        }
        needs_external = st.is_external_selected() && !st.external_timer_armed;
        if needs_external {
            st.external_timer_armed = true;
        }
        if !st.is_external_selected() && st.external_timer_armed {
            st.external_timer_armed = false;
            stop_external = true;
        }
        Plan {
            dpi: st.dpi,
            view: st.view_mode,
            is_dark: st.is_dark,
            font_size: st.config.font_size,
            render_html: st.config.render_html_markdown,
            body_hwnd: st.body_hwnd,
            title_hwnd: st.title_hwnd,
            search_hwnd: st.search_hwnd,
            preview_hwnd: st.preview_hwnd,
            show_font_picker: st.settings_open && st.settings_ui.picker.is_some(),
            title: st.title_text.clone(),
            content: st.content_text.clone(),
            has_doc: !matches!(st.selection, Selection::None),
            preview_dirty: st.preview_dirty,
            base_dir: ops::base_dir_of(st),
            pending_focus_search: pending,
            panel,
            prompt: super::model::prompt_open(),
            ink: st.theme.ink,
            faint: st.theme.ink_faint,
        }
    });
    let Some(plan) = plan else { return };
    if needs_toast {
        unsafe { SetTimer(hwnd, TIMER_TOAST, 3200, None) };
    }
    if needs_external {
        unsafe { SetTimer(hwnd, TIMER_EXTERNAL_POLL, 1000, None) };
    }
    if stop_external {
        unsafe { KillTimer(hwnd, TIMER_EXTERNAL_POLL) };
    }
    let Some(layout) = with_state(hwnd, |st| Layout::compute(st, w, h)) else { return };
    // 内部装载保护区：以下全部子控件设置（位置、字体、文本）期间忽略 EN_CHANGE，
    // 因为 EM_SETCHARFORMAT / SetWindowText 都可能同步触发 EN_CHANGE 重入。
    with_state(hwnd, |st| st.begin_suppress());
    relayout_inner(hwnd, &plan, &layout, w, h);
    with_state(hwnd, |st| st.end_suppress());
    invalidate(hwnd);
}

/// relayout 的受保护内部实现（调用方已进入 suppress_change 保护区）。
fn relayout_inner(hwnd: HWND, plan: &Plan, layout: &Layout, _w: i32, _h: i32) {
    let s = layout.scale;
    let px = |v: f64| -> i32 { (v * s).round() as i32 };

    // ---- 子控件位置与显隐 ----
    use super::scrollbar;
    if !plan.title_hwnd.is_null() {
        rich_place(plan.title_hwnd, layout.title_edit, !plan.panel && !plan.prompt && plan.has_doc);
    }
    if !plan.body_hwnd.is_null() {
        let show = !plan.panel && !plan.prompt && plan.has_doc && plan.view != ViewMode::Preview;
        rich_place(plan.body_hwnd, layout.body_edit, show);
        // 利用已有右边距，保留分隔线的拖动命中带。
        let mut bar = layout.body_edit;
        bar.left = bar.right;
        bar.right += px(11.);
        scrollbar::place(hwnd, scrollbar::BODY, bar, show);
    }
    if !plan.search_hwnd.is_null() {
        let inner = RECT {
            left: layout.search.left + px(32.0),
            top: layout.search.top + px(6.0),
            right: layout.search.right - px(10.0),
            bottom: layout.search.bottom - px(6.0),
        };
        let show = layout.sidebar.right > 0 && !plan.panel && !plan.prompt;
        rich_place(plan.search_hwnd, inner, show);
    }
    if !plan.preview_hwnd.is_null() {
        let show = !plan.panel && !plan.prompt && plan.has_doc && plan.view != ViewMode::Edit;
        // 单栏预览时编辑区为空，预览区已由布局设置为整个正文区域。
        let mut rc = layout.preview;
        // 固定留出滑块和窗口缩放边缘的空间，避免长短文切换时反复换行。
        let mut bar = rc;
        bar.right -= px(6.);
        bar.left = bar.right - px(12.);
        rc.right = bar.left;
        scrollbar::place(hwnd, scrollbar::PREVIEW, bar, show);
        unsafe {
            MoveWindow(
                plan.preview_hwnd,
                rc.left,
                rc.top,
                (rc.right - rc.left).max(0),
                (rc.bottom - rc.top).max(0),
                1,
            );
            ShowWindow(plan.preview_hwnd, if show { SW_SHOWNA } else { SW_HIDE });
        }
        if show && plan.preview_dirty {
            // 预览子窗自己处理排版与绘制，不在此处同步等待（避免大文档卡住输入）
            crate::preview::set_content(
                plan.preview_hwnd,
                &plan.content,
                &plan.base_dir,
                plan.font_size,
                plan.is_dark,
                plan.render_html,
            );
            with_state(hwnd, |st| st.preview_dirty = false);
        }
    }
    // 输入框浮层：显示/隐藏并聚焦
    if let Some(prompt_edit) = super::model::prompt_edit_child(hwnd) {
        if plan.prompt {
            let (_, edit_rc) = super::paint::prompt_geometry(&layout);
            rich_place(prompt_edit, edit_rc, true);
            unsafe { SetFocus(prompt_edit) };
        } else {
            unsafe { ShowWindow(prompt_edit, SW_HIDE) };
        }
    }
    if plan.pending_focus_search && !plan.search_hwnd.is_null() {
        unsafe { SetFocus(plan.search_hwnd) };
    }

    // ---- 字体与颜色（先格式后文本：避免格式套用后 EN_CHANGE 被误判） ----
    style_children(hwnd, plan, layout);

    // ---- 文本同步 ----
    sync_texts(hwnd, plan);
    settings::fonts::place(hwnd, layout, plan.show_font_picker && !plan.prompt, plan.is_dark, plan.ink);
}

/// 调整子控件位置与显隐。
pub(super) fn rich_place(hwnd: HWND, rc: RECT, show: bool) {
    if hwnd.is_null() {
        return;
    }
    unsafe {
        // 显示时必须带 SWP_SHOWWINDOW，隐藏时带 SWP_HIDEWINDOW：
        // 子控件一旦被隐藏，仅调整位置不会自动重新显示。
        let flags = SWP_NOZORDER
            | SWP_NOACTIVATE
            | if show {
                windows_sys::Win32::UI::WindowsAndMessaging::SWP_SHOWWINDOW
            } else {
                windows_sys::Win32::UI::WindowsAndMessaging::SWP_HIDEWINDOW
            };
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            rc.left,
            rc.top,
            (rc.right - rc.left).max(0),
            (rc.bottom - rc.top).max(0),
            flags,
        );
    }
}

/// 应用字体/背景色到各 RichEdit 子控件。
///
/// 仅在样式签名（字号/颜色/DPI/边距）真正变化时才设置：每次 relayout 都重设
/// `EM_SETCHARFORMAT(SCF_ALL)` 会在正文控件里产生冗余操作并干扰撤销。
fn style_children(hwnd: HWND, plan: &Plan, _layout: &Layout) {
    let s = plan.dpi as f64 / 96.0;
    // 亮色底：标题与正文纯白，搜索框浅暖灰；暗色保持原样
    // 标题、编辑区和分栏预览使用同一纸色，避免深色模式出现两块黑色矩形。
    let fonts = crate::shared::fonts();
    with_state(hwnd, |st| {
        let sig = &mut st.style_sig;
        if sig.fonts.body != fonts.body {
            sig.body = None;
            sig.title = None;
        }
        if sig.fonts.ui != fonts.ui {
            sig.search = None;
        }
        sig.fonts = fonts.clone();
    });
    let editor_bg = if plan.is_dark { super::theme::Palette::dark().paper } else { 0xffffff };
    if !plan.body_hwnd.is_null() {
        let size = ((plan.font_size as f64 * s).round() as i32).max(10);
        let ml = (2.0 * s) as i32;
        let mr = (10.0 * s) as i32;
        let sig = (size, plan.ink, ml, mr);
        let changed = with_state(hwnd, |st| {
            // 控件句柄变化（窗口重建）时必须重设，不能沿用旧签名
            if st.style_sig.body == Some(sig) {
                false
            } else {
                st.style_sig.body = Some(sig);
                true
            }
        })
        .unwrap_or(true);
        if changed {
            richedit::set_background(plan.body_hwnd, editor_bg);
            richedit::set_font(plan.body_hwnd, &fonts.body, size, 400, false, plan.ink);
            // 左缩进与预览区对齐
            richedit::set_margins(plan.body_hwnd, ml, mr);
        }
    }
    if !plan.title_hwnd.is_null() {
        let sig = ((20.0 * s).round() as i32, plan.ink);
        let changed = with_state(hwnd, |st| {
            if st.style_sig.title == Some(sig) {
                false
            } else {
                st.style_sig.title = Some(sig);
                true
            }
        })
        .unwrap_or(true);
        if changed {
            richedit::set_background(plan.title_hwnd, editor_bg);
            richedit::set_font(plan.title_hwnd, &fonts.body, sig.0, 700, false, plan.ink);
        }
    }
    if !plan.search_hwnd.is_null() {
        // 搜索框亮色 #f1ede4，与标题/正文的纯白区分
        let sbg = if plan.is_dark { 0x2c2a27 } else { 0xf1ede4 };
        let sig = ((13.0 * s).round() as i32, plan.faint);
        let changed = with_state(hwnd, |st| {
            if st.style_sig.search == Some(sig) {
                false
            } else {
                st.style_sig.search = Some(sig);
                true
            }
        })
        .unwrap_or(true);
        if changed {
            if let Some(prompt) = super::model::prompt_edit_child(hwnd) {
                richedit::set_font(prompt, &fonts.ui, sig.0, 400, false, plan.ink);
            }
            richedit::set_background(plan.search_hwnd, sbg);
            richedit::set_font(plan.search_hwnd, &fonts.ui, sig.0, 400, false, plan.faint);
        }
    }
}

/// 把状态中的标题与正文写入 RichEdit（仅在内容不同步时设置，避免重置输入法合成）。
fn sync_texts(_hwnd: HWND, plan: &Plan) {
    // 只在控件内容与状态不一致时设置；调用方已处于 suppress_change 保护区，
    // 期间同步触发的 EN_CHANGE 会被 on_body_changed / on_title_changed 忽略。
    if !plan.title_hwnd.is_null() {
        let current = richedit::get_text(plan.title_hwnd);
        if current != plan.title {
            richedit::set_text(plan.title_hwnd, &plan.title);
            richedit::set_sel(plan.title_hwnd, 0, 0, false);
        }
    }
    if !plan.body_hwnd.is_null() {
        let current = richedit::get_text(plan.body_hwnd);
        if current != plan.content {
            richedit::set_text(plan.body_hwnd, &plan.content);
            richedit::set_sel(plan.body_hwnd, 0, 0, false);
        }
    }
}

/// 选中笔记（走草稿保护：先安全处理来源，再恢复目标草稿或读取目标）。
pub fn select_note_with_draft(hwnd: HWND, id: &str) {
    let target = Selection::Note(id.to_string());
    // 点击当前项且仍有未保存编辑/冲突：原地保留当前稿，不重新读盘、不入栈重复草稿
    let same_unsaved = with_state(hwnd, |st| {
        st.selection == target && ops::has_unsaved_edits(st)
    })
    .unwrap_or(false);
    if same_unsaved {
        return;
    }
    // 第一步：来源先安全处理（自动保存开启则保存，关闭则入栈草稿；失败/冲突原地保留）
    if !leave_current(hwnd, DraftPolicy::Auto) {
        return;
    }
    // 第二步：目标有挂起草稿则显式恢复（保留草稿原始基线），否则从磁盘重读
    let restored = with_state(hwnd, |st| ops::try_restore_draft(st, &target)).unwrap_or(false);
    if restored {
        after_note_change(hwnd);
        return;
    }
    let ok = with_state(hwnd, |st| ops::select_note(st, id)).unwrap_or(false);
    if ok {
        after_note_change(hwnd);
    } else {
        // 目标读取失败：当前状态仍是来源原文，撤销刚入栈的来源副本，避免产生陈旧重复草稿
        with_state(hwnd, |st| ops::drop_pending_for_current(st));
        invalidate(hwnd);
    }
}

/// 选中外部文件（列表中的外部文件）：来源先安全处理，再恢复目标草稿或重开目标。
pub fn select_external_with_draft(hwnd: HWND, id: &str) {
    let target = Selection::External(id.to_string());
    // 点击当前项且仍有未保存编辑/冲突：原地保留当前稿，不重新读盘覆盖草稿
    let same_unsaved = with_state(hwnd, |st| {
        st.selection == target && ops::has_unsaved_edits(st)
    })
    .unwrap_or(false);
    if same_unsaved {
        return;
    }
    // 第一步：来源先安全处理（外部文件同样先核对磁盘快照，失败/冲突原地保留）
    if !leave_current(hwnd, DraftPolicy::Auto) {
        return;
    }
    // 第二步：同路径已有挂起草稿时直接恢复该草稿，保留其原始磁盘基线，不被当前磁盘悄悄更新
    let restored = with_state(hwnd, |st| ops::try_restore_draft(st, &target)).unwrap_or(false);
    if restored {
        after_note_change(hwnd);
        return;
    }
    let path = with_state(hwnd, |st| {
        st.external_files.iter().find(|f| f.id() == id).map(|f| f.path.clone())
    })
    .flatten();
    if let Some(path) = path {
        let res = with_state(hwnd, |st| ops::open_external(st, &path));
        if let Err(err) = res.unwrap_or_else(|| Err("窗口状态不可用".into())) {
            // 目标打开失败：来源状态未被改写，撤销刚入栈的来源副本并提示
            with_state(hwnd, |st| {
                ops::drop_pending_for_current(st);
                ops::push_toast(st, err, true);
            });
            arm_toast_timer(hwnd);
        }
        after_note_change(hwnd);
    }
}

/// 离开当前编辑对象前的草稿处理。返回 true 表示可以切换；false 表示保存失败/冲突，
/// 必须留在当前笔记（草稿保留）。
///
/// - 库内笔记自动保存开启：强制保存，冲突/失败时拒绝切换并保留草稿；
/// - 自动保存关闭：当前草稿暂存到 `pending_drafts`，切回时恢复；
/// - 外部文件：同样先核对磁盘快照再保存，失败不覆盖、不离开；
/// - 若该笔记此前已有暂存草稿、且再离开的是同一篇，草稿保持在表中不丢失。
pub fn leave_current(hwnd: HWND, policy: DraftPolicy) -> bool {
    let (ok, _saved) = with_state(hwnd, |st| match ops::prepare_leave(st, policy) {
        Ok(draft) => {
            if let Some(draft) = draft {
                ops::stash_draft(st, draft);
            }
            (true, false)
        }
        Err(()) => (false, false),
    })
    .unwrap_or((true, false));
    if !ok {
        // 保存失败：保留当前画面与草稿，提示已由 save_current 写入
        invalidate(hwnd);
    }
    ok
}

/// 当前编辑对象内容/选择变化后：同步子控件、预览与列表，并提示停靠计时器。
pub fn after_note_change(hwnd: HWND) {
    let dirty = with_state(hwnd, |st| {
        st.preview_dirty = true;
        // 有未保存草稿时启动自动保存防抖
        let dirty = st.save_state == SaveState::Dirty;
        dirty
    })
    .unwrap_or(false);
    relayout(hwnd);
    if dirty {
        arm_autosave(hwnd);
    }
    arm_aux_timers(hwnd);
    update_window_title(hwnd);
}

/// 按当前状态启动或停止提示条计时器与外部文件轮询计时器。
pub fn arm_aux_timers(hwnd: HWND) {
    let (toast, external) = with_state(hwnd, |st| {
        let toast = st.toast.is_some();
        let external = st.is_external_selected();
        let mut start_toast = false;
        if toast && !st.toast_timer_armed {
            st.toast_timer_armed = true;
            start_toast = true;
        } else if !toast && st.toast_timer_armed {
            st.toast_timer_armed = false;
            unsafe { KillTimer(hwnd, TIMER_TOAST) };
        }
        let mut start_ext = false;
        if external && !st.external_timer_armed {
            st.external_timer_armed = true;
            start_ext = true;
        } else if !external && st.external_timer_armed {
            st.external_timer_armed = false;
            unsafe { KillTimer(hwnd, TIMER_EXTERNAL_POLL) };
        }
        (start_toast, start_ext)
    })
    .unwrap_or((false, false));
    unsafe {
        if toast {
            SetTimer(hwnd, TIMER_TOAST, 3200, None);
        }
        if external {
            SetTimer(hwnd, TIMER_EXTERNAL_POLL, 1000, None);
        }
    }
}

/// 启动/重置 900ms 自动保存计时器。
pub fn arm_autosave(hwnd: HWND) {
    unsafe {
        SetTimer(hwnd, TIMER_AUTOSAVE, 900, None);
    }
}

/// 手动保存或自动保存：返回是否成功。
pub fn save_now(hwnd: HWND, force: bool) -> bool {
    let outcome = with_state(hwnd, |st| ops::save_current(st, force)).unwrap_or(SaveOutcome::Skipped);
    unsafe {
        KillTimer(hwnd, TIMER_AUTOSAVE);
    }
    match outcome {
        SaveOutcome::Saved => {
            // 保存成功后更新窗口标题与列表元信息
            relayout(hwnd);
            update_window_title(hwnd);
            true
        }
        SaveOutcome::Skipped | SaveOutcome::Failed => {
            if force {
                // 手动保存时即使是空白/未选中也要刷新提示条
                relayout(hwnd);
            }
            outcome != SaveOutcome::Failed
        }
    }
}

/// 更新顶层窗口标题为「花笺 — 标题」。
pub fn update_window_title(hwnd: HWND) {
    let title = with_state(hwnd, |st| super::model::window_title(st))
        .unwrap_or_else(|| "花笺".to_string());
    let wide = super::util::wide(&title);
    unsafe {
        SetWindowTextW(hwnd, wide.as_ptr());
    }
}

/// 离开当前编辑对象前按“自动保存”设置处理草稿：开启则保存，关闭则暂存到 pending_drafts
/// （与切换笔记同一策略），保证后续不会把未保存内容静默写回磁盘。
fn stash_current_draft(hwnd: HWND) {
    let _ = with_state(hwnd, |st| {
        // DraftPolicy::Auto 内部按 note_auto_save / external_file_auto_save 展开：
        // 开启则写盘，关闭则只保留草稿，不会静默写回
        if let Ok(Some(draft)) = ops::prepare_leave(st, DraftPolicy::Auto) {
            ops::stash_draft(st, draft);
        }
    });
}

/// 打开快捷便签。
pub fn open_quick_note(hwnd: HWND) {
    let note_id = with_state(hwnd, |st| match &st.selection {
        Selection::Note(id) => Some(id.clone()),
        _ => None,
    })
    .flatten();
    // 自动保存开启时先保存当前笔记，避免小窗读取旧内容；关闭自动保存时暂存草稿、不得静默写回
    stash_current_draft(hwnd);
    crate::pad::open(note_id, false);
}

/// 钉为磁贴：针对当前选中的笔记。
pub fn toggle_pin(hwnd: HWND) {
    let note_id = with_state(hwnd, |st| match &st.selection {
        Selection::Note(id) => Some(id.clone()),
        _ => None,
    })
    .flatten();
    pin_note(hwnd, note_id.as_deref().unwrap_or(""));
}

/// 钉指定笔记为磁贴。
pub fn pin_note(hwnd: HWND, note_id: &str) {
    if note_id.is_empty() {
        return;
    }
    // 若钉的是当前正在编辑的笔记，先保存
    let is_current = with_state(hwnd, |st| matches!(&st.selection, Selection::Note(id) if id == note_id))
        .unwrap_or(false);
    if is_current {
        stash_current_draft(hwnd);
    }
    crate::pad::open(Some(note_id.to_string()), true);
}

/// 格式化按钮点击：在正文 RichEdit 上执行 Markdown 格式化。
pub fn apply_format_action(hwnd: HWND, action: FormatAction) {
    let body = with_state(hwnd, |st| st.body_hwnd).unwrap_or(std::ptr::null_mut());
    if body.is_null() {
        return;
    }
    // 读取当前正文与选区（UTF-16 → UTF-8 字节）
    let text = richedit::get_text(body);
    let (sel_a, sel_b) = richedit::get_sel(body);
    let byte_a = utf16_to_byte(&text, sel_a);
    let byte_b = utf16_to_byte(&text, sel_b);
    let result = super::format::apply_format(&text, byte_a, byte_b, action);
    with_state(hwnd, |st| {
        st.begin_suppress();
        st.content_text = result.text.clone();
        st.char_count = ops::count_words(&st.content_text);
        st.byte_size = st.content_text.len();
        st.preview_dirty = true;
        st.save_state = SaveState::Dirty;
    });
    richedit::set_text(body, &result.text);
    let a16 = byte_to_utf16(&result.text, result.sel_start);
    let b16 = byte_to_utf16(&result.text, result.sel_end);
    richedit::set_sel(body, a16, b16, true);
    with_state(hwnd, |st| st.end_suppress());
    richedit::focus(body);
    relayout(hwnd);
    push_preview(hwnd);
    arm_autosave(hwnd);
}

/// 正文 RichEdit 文本变化（用户输入或程序设置后触发）。
pub fn on_body_changed(hwnd: HWND) {
    let body = with_state(hwnd, |st| st.body_hwnd).unwrap_or(std::ptr::null_mut());
    if body.is_null() {
        return;
    }
    let suppress = with_state(hwnd, |st| st.is_suppressed() || matches!(st.selection, Selection::None))
        .unwrap_or(true);
    if suppress {
        return;
    }
    let text = richedit::get_text(body);
    let changed = with_state(hwnd, |st| {
        if st.content_text == text {
            false
        } else {
            st.content_text = text;
            st.char_count = ops::count_words(&st.content_text);
            st.byte_size = st.content_text.len();
            st.save_state = SaveState::Dirty;
            st.preview_dirty = true;
            true
        }
    })
    .unwrap_or(false);
    if changed {
        // 预览重排较重：用 120ms 防抖计时器刷新，避免每次按键都整篇重排
        let visible = with_state(hwnd, |st| st.view_mode != ViewMode::Edit && st.preview_hwnd != std::ptr::null_mut())
            .unwrap_or(false);
        if visible {
            unsafe { SetTimer(hwnd, TIMER_PREVIEW, 120, None) };
        }
        arm_autosave(hwnd);
        invalidate(hwnd);
    }
}

/// 把当前正文推送到预览子窗口（仅当预览可见时）。
pub fn push_preview(hwnd: HWND) {
    let data = with_state(hwnd, |st| {
        if st.preview_hwnd.is_null() || st.view_mode == ViewMode::Edit {
            return None;
        }
        Some((
            st.preview_hwnd,
            st.content_text.clone(),
            ops::base_dir_of(st),
            st.config.font_size,
            st.is_dark,
            st.config.render_html_markdown,
        ))
    })
    .flatten();
    if let Some((preview, content, dir, font, dark, html)) = data {
        crate::preview::set_content(preview, &content, &dir, font, dark, html);
        with_state(hwnd, |st| st.preview_dirty = false);
    }
}

/// 标题 RichEdit 文本变化。
pub fn on_title_changed(hwnd: HWND) {
    let title = with_state(hwnd, |st| st.title_hwnd).unwrap_or(std::ptr::null_mut());
    if title.is_null() {
        return;
    }
    let suppress = with_state(hwnd, |st| st.is_suppressed() || matches!(st.selection, Selection::None))
        .unwrap_or(true);
    if suppress {
        return;
    }
    let text = richedit::get_text(title);
    let changed = with_state(hwnd, |st| {
        if st.title_text == text {
            false
        } else {
            st.title_text = text;
            st.save_state = SaveState::Dirty;
            true
        }
    })
    .unwrap_or(false);
    if changed {
        arm_autosave(hwnd);
        update_window_title(hwnd);
    }
}

/// 搜索框文本变化：更新过滤条件并回到列表顶部。
pub fn on_search_changed(hwnd: HWND) {
    let search = with_state(hwnd, |st| st.search_hwnd).unwrap_or(std::ptr::null_mut());
    if search.is_null() {
        return;
    }
    if with_state(hwnd, |st| st.is_suppressed()).unwrap_or(false) {
        return;
    }
    let text = richedit::get_text(search);
    with_state(hwnd, |st| {
        if st.filter != text {
            st.filter = text;
            st.list_scroll = 0;
        }
    });
    // 列表高度变化需要更新滚动范围
    relayout(hwnd);
}

/// 光标移动：更新状态栏行号。
pub fn on_sel_changed(hwnd: HWND) {
    let body = with_state(hwnd, |st| st.body_hwnd).unwrap_or(std::ptr::null_mut());
    if body.is_null() {
        return;
    }
    let line = richedit::caret_line(body) + 1;
    let changed = with_state(hwnd, |st| {
        if st.cursor_line != line {
            st.cursor_line = line;
            true
        } else {
            false
        }
    })
    .unwrap_or(false);
    if changed {
        invalidate(hwnd);
    }
}

/// 正文滚动（用户滚动 RichEdit）：同步把预览定位到可见块起点。
/// 由 `EN_VSCROLL`/`EN_UPDATE` 触发；程序定位时通过 `suppress_change` 以外的
/// `scroll_from_preview` 标志避免回环。
pub fn on_body_scrolled(hwnd: HWND) {
    super::scrollbar::refresh(hwnd, super::scrollbar::BODY);
    let sync = with_state(hwnd, |st| {
        !st.scroll_from_preview && st.config.split_scroll_sync && !st.preview_dirty && st.view_mode == ViewMode::Split
    })
    .unwrap_or(false);
    if !sync {
        return;
    }
    let some = with_state(hwnd, |st| {
        let body = st.body_hwnd;
        if body.is_null() {
            return None;
        }
        // 两栏排版高度通常不同，滑到底时直接对齐末尾。
        let at_end = super::scrollbar::body_range(body)
            .is_some_and(|(pos, max, _)| max > 0 && pos >= max);
        let byte = if at_end {
            st.content_text.len()
        } else {
            let char_index = richedit::line_index(body, richedit::first_visible_line(body));
            utf16_to_byte(&st.content_text, char_index)
        };
        Some((st.preview_hwnd, byte))
    })
    .flatten();
    if let Some((preview, byte)) = some {
        if !preview.is_null() {
            crate::preview::scroll_to(preview, byte);
        }
    }
}

/// 预览用户滚动（WM_APP+41）：把正文滚动到对应字节所在行。
pub fn on_preview_scroll(hwnd: HWND, byte_offset: usize) {
    let some = with_state(hwnd, |st| {
        if !st.config.split_scroll_sync || st.view_mode != ViewMode::Split {
            return None;
        }
        let body = st.body_hwnd;
        if body.is_null() {
            return None;
        }
        if st.preview_dirty { return None; }
        st.scroll_from_preview = true;
        Some((body, byte_to_utf16(&st.content_text, byte_offset)))
    })
    .flatten();
    let Some((body, index)) = some else { return };
    // RichEdit 按折行后的显示行滚动，不能用源文的换行符个数代替。
    let line = richedit::line_from_char(body, index);
    super::scrollbar::scroll_body(body, line as i32);
    with_state(hwnd, |st| st.scroll_from_preview = false);
}

/// 预览任务复选框点击（WM_APP+40）：校验后翻转源文 `[ ]` / `[x]`。
///
/// 只替换方括号中间的 1 个字符（`EM_REPLACESEL`，可撤销），不再整篇 `set_text`
/// 清空撤销栈；操作前后保存并恢复原选区。预览里给出的 `byte_offset` 是相对预览
/// 内容的源文 UTF-8 字节位置，若预览仍有未刷新的正文更改（`preview_dirty`），该
/// 偏移可能已过时：先刷新预览，再拒绝过时点击。
pub fn on_preview_task(hwnd: HWND, byte_offset: usize, want_checked: bool) {
    // 1. 预览落后于正文时先刷新，过时的偏移直接拒绝（刷新后偏移仍可能过期，不猜）
    let stale = with_state(hwnd, |st| st.preview_dirty).unwrap_or(false);
    if stale {
        push_preview(hwnd);
        return;
    }
    let body = with_state(hwnd, |st| st.body_hwnd).unwrap_or(std::ptr::null_mut());
    if body.is_null() {
        return;
    }
    // 2. 以正文控件当前文本为准定位 `[`：源文 `content_text` 用 `\n` 换行，而 RichEdit
    //    内部用 `\r`（读取时再转回 `\n`），两者字节偏移不能直接混用，统一换算到 UTF-16 码元位置
    let text = richedit::get_text(body);
    let mut pos = byte_offset.min(text.len());
    while pos > 0 && !text.is_char_boundary(pos) {
        pos -= 1;
    }
    // 源文中 [ 位置后应紧跟空格或 x/X 再跟 ]；若给出的位置略有偏差，向前回退 2 字节内查找
    let bytes = text.as_bytes();
    let mut pos_found = None;
    let lo = pos.saturating_sub(2);
    for cand in (lo..=pos).rev() {
        if !text.is_char_boundary(cand) {
            continue;
        }
        if cand + 2 < bytes.len()
            && bytes[cand] == b'['
            && bytes[cand + 2] == b']'
            && matches!(bytes[cand + 1], b' ' | b'x' | b'X')
        {
            pos_found = Some(cand);
            break;
        }
    }
    let Some(pos) = pos_found else { return };
    let mark = bytes[pos + 1];
    let new_mark = if want_checked { b'x' } else { b' ' };
    if mark == new_mark {
        return;
    }
    // 3. 标记字符（1 个 ASCII 字节）在 RichEdit 中的 UTF-16 位置；emoji 占 2 个码元，
    //    必须按 UTF-16 计数而不是字符数或字节数
    let mark_u16 = byte_to_utf16(&text, pos + 1);
    let new_text = (new_mark as char).to_string();
    // 4. 只选中该字符 → 可撤销替换 → 恢复原选区（左/右锚点按原顺序还原）
    with_state(hwnd, |st| {
        st.begin_suppress();
        let (a, b) = richedit::get_sel(body);
        richedit::set_sel(body, mark_u16, mark_u16 + 1, false);
        richedit::replace_sel(body, &new_text);
        let len = richedit::get_text(body).encode_utf16().count();
        // 原选区在替换点之后时长度不变（1 换 1），直接还原；越界则夹到文本末尾
        richedit::set_sel(body, a.min(len), b.min(len), false);
        st.end_suppress();
    });
    // 5. 按控件实际文本同步状态（保留撤销栈，不整篇重设）
    on_body_changed(hwnd);
    unsafe { KillTimer(hwnd, TIMER_PREVIEW) };
    push_preview(hwnd);
    arm_autosave(hwnd);
    invalidate(hwnd);
}

/// 跨窗笔记变更（shared::WM_CHANGED）：按 ID 刷新列表与当前文档。
pub fn on_shared_changed(hwnd: HWND, id: String) {
    let (need_reload_selected, is_current) = with_state(hwnd, |st| {
        let current = matches!(&st.selection, Selection::Note(sel) if sel == &id);
        (current, current)
    })
    .unwrap_or((false, false));
    if id.is_empty() || !need_reload_selected {
        // 仅列表变化：只重拉元数据
        let _ = with_state(hwnd, |st| ops::reload_notes(st));
        let _ = with_state(hwnd, |st| {
            // 清理已失效的草稿（笔记被删）
            let notes_ids: Vec<String> = st.notes.iter().map(|n| n.id.clone()).collect();
            st.pending_drafts.retain(|d| match &d.selection {
                Selection::Note(nid) => notes_ids.contains(nid),
                _ => true,
            });
        });
        relayout(hwnd);
        return;
    }
    if is_current {
        // 当前笔记在别处被修改：若本窗口无未保存修改则重新读取
        let state = with_state(hwnd, |st| st.save_state).unwrap_or(SaveState::Idle);
        if state != SaveState::Dirty && state != SaveState::Error {
            let ok = with_state(hwnd, |st| {
                match st.store().read_note(&id) {
                    Ok(note) => {
                        ops::apply_note(st, note);
                        true
                    }
                    Err(_) => {
                        ops::clear_selection(st);
                        false
                    }
                }
            })
            .unwrap_or(false);
            let _ = ok;
            let _ = with_state(hwnd, |st| ops::reload_notes(st));
            after_note_change(hwnd);
        } else {
            // 有本地修改：保留草稿，只刷新列表
            let _ = with_state(hwnd, |st| {
                ops::push_toast(st, "该笔记已在其他窗口被修改，当前草稿已保留", true);
                ops::reload_notes(st)
            });
            relayout(hwnd);
        }
    }
}

/// 配置变更（shared::WM_CONFIG_CHANGED）：重读内存配置并应用主题。
pub fn on_config_changed(hwnd: HWND) {
    with_state(hwnd, |st| {
        st.reload_config();
        st.preview_dirty = true;
        // 配置切换了默认视图时只在用户未手动改视图时跟随；这里保持当前视图不变
    });
    relayout(hwnd);
    let preview = with_state(hwnd, |st| st.preview_hwnd).unwrap_or(std::ptr::null_mut());
    if !preview.is_null() {
        let data = with_state(hwnd, |st| {
            (st.content_text.clone(), ops::base_dir_of(st), st.config.font_size, st.is_dark, st.config.render_html_markdown, st.preview_dirty)
        });
        if let Some((content, dir, font, dark, html, _)) = data {
            if with_state(hwnd, |st| st.selection != Selection::None).unwrap_or(false) {
                crate::preview::set_content(preview, &content, &dir, font, dark, html);
            }
        }
    }
}

/// 定时器触发。
pub fn on_timer(hwnd: HWND, id: usize) {
    match id {
        TIMER_AUTOSAVE => {
            unsafe { KillTimer(hwnd, TIMER_AUTOSAVE) };
            let (dirty, auto) = with_state(hwnd, |st| {
                let auto = if st.is_external_selected() {
                    st.config.external_file_auto_save
                } else {
                    st.config.note_auto_save
                };
                (st.save_state == SaveState::Dirty, auto)
            })
            .unwrap_or((false, false));
            if dirty && auto {
                let _ = save_now(hwnd, false);
            }
        }
        TIMER_EXTERNAL_POLL => {
            let change = with_state(hwnd, |st| ops::poll_external(st)).unwrap_or(ops::ExternalChange::None);
            if change != ops::ExternalChange::None {
                relayout(hwnd);
            }
        }
        TIMER_TOAST => {
            unsafe { KillTimer(hwnd, TIMER_TOAST) };
            with_state(hwnd, |st| {
                st.toast = None;
                st.toast_timer_armed = false;
            });
            invalidate(hwnd);
        }
        TIMER_PREVIEW => {
            unsafe { KillTimer(hwnd, TIMER_PREVIEW) };
            push_preview(hwnd);
        }
        _ => {}
    }
}

/// 提示条显示时启动自动消失计时器。
pub fn arm_toast_timer(hwnd: HWND) {
    with_state(hwnd, |st| st.toast_timer_armed = true);
    unsafe {
        KillTimer(hwnd, TIMER_TOAST);
        SetTimer(hwnd, TIMER_TOAST, 3200, None);
    }
}

/// 处理待打开的请求（来自 library::open 的队列）。
pub fn process_open_request(hwnd: HWND, req: super::model::OpenRequest) {
    if let Some(path) = req.external {
        // 统一规范路径，与 external_files 中记录的 id 对齐
        let canonical = std::fs::canonicalize(&path).unwrap_or(path);
        let existing_id = with_state(hwnd, |st| {
            st.external_files
                .iter()
                .find(|f| f.path == canonical)
                .map(|f| f.id())
        })
        .flatten();
        if let Some(id) = existing_id {
            // 已在列表中的外部文件：走统一选择入口（来源先保护、同路径草稿优先恢复、点当前项不覆盖草稿）
            select_external_with_draft(hwnd, &id);
            return;
        }
        // 新外部文件：先离开当前（草稿保护），再打开
        if !leave_current(hwnd, DraftPolicy::Auto) {
            return;
        }
        let res = with_state(hwnd, |st| ops::open_external(st, &canonical));
        if let Err(err) = res.unwrap_or_else(|| Err("窗口状态不可用".into())) {
            with_state(hwnd, |st| {
                ops::drop_pending_for_current(st);
                ops::push_toast(st, err, true);
            });
            arm_toast_timer(hwnd);
        }
        after_note_change(hwnd);
        return;
    }
    if let Some(id) = req.note_id {
        select_note_with_draft(hwnd, &id);
    }
}

/// 窗口关闭（× 或系统关闭）时的保存与「关闭到托盘」决策。
/// 返回 true 表示允许继续走关闭流程；返回 false 表示留在当前窗口（无提示，未保存内容保留）。
pub fn confirm_leave_for_close(hwnd: HWND, close_to_tray: bool) -> bool {
    let (state, panel_open) = with_state(hwnd, |st| (st.save_state, st.settings_open || st.about_open || st.prompt || super::model::prompt_open()))
        .unwrap_or((SaveState::Idle, false));
    if panel_open {
        with_state(hwnd, |st| {
            settings::close(st);
            st.about_open = false;
        });
        relayout(hwnd);
        return false;
    }
    if state == SaveState::Dirty {
        // 自动保存开启则先尝试保存；失败/冲突时保留当前窗口与草稿，不弹放弃确认
        let auto = with_state(hwnd, |st| {
            if st.is_external_selected() { st.config.external_file_auto_save } else { st.config.note_auto_save }
        })
        .unwrap_or(true);
        if auto {
            // 与手动保存、自动保存一致：外部文件已变更或删除时拒绝写入并中止退出
            if !save_now(hwnd, false) {
                return false;
            }
        }
    }
    // 仍存在未保存草稿（自动保存关闭，或保存失败/冲突处于 Error）：
    // 关闭到托盘时保留主窗实例（仅隐藏，不销毁），保证草稿与编辑状态原样保留；
    // 退出流程由 WM_QUERY_EXIT 统一询问。
    let unsaved = with_state(hwnd, |st| draft_count(st) > 0).unwrap_or(false);
    if close_to_tray && unsaved {
        // 有未保存草稿：隐藏入托盘而不销毁，托盘再次唤起直接恢复当前实例
        unsafe {
            ShowWindow(hwnd, SW_HIDE);
        }
        return false;
    }
    true
}

/// 统计当前窗口内所有未保存草稿（当前编辑对象 + 已切走的 pending_drafts），
/// 每个条目返回用于提示的名称（笔记标题/外部文件名）。
fn collect_drafts(state: &mut MainState) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    // 当前编辑对象为 Dirty 或 Error 时计入
    if !matches!(state.selection, Selection::None)
        && (state.save_state == SaveState::Dirty || state.save_state == SaveState::Error)
    {
        let name = draft_display_name(state);
        names.push(name);
    }
    for draft in &state.pending_drafts {
        let name = match &draft.selection {
            Selection::Note(id) => {
                let title = draft.title.trim();
                if title.is_empty() {
                    format!("无标题笔记（{}）", short_id(&id))
                } else {
                    title.to_string()
                }
            }
            Selection::External(id) => {
                let name = draft.title.trim();
                if name.is_empty() { id.clone() } else { name.to_string() }
            }
            Selection::None => continue,
        };
        names.push(name);
    }
    names
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// 草稿计数（不弹框）。
pub(super) fn draft_count(state: &mut MainState) -> usize {
    let mut n = 0usize;
    if !matches!(state.selection, Selection::None)
        && (state.save_state == SaveState::Dirty || state.save_state == SaveState::Error)
    {
        n += 1;
    }
    n + state.pending_drafts.len()
}

fn draft_display_name(state: &MainState) -> String {
    if state.is_external_selected() {
        let t = state.title_text.trim();
        if !t.is_empty() {
            return t.to_string();
        }
        return state
            .selected_external_index()
            .and_then(|i| state.external_files[i].path.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("外部文件")
            .to_string();
    }
    let t = state.title_text.trim();
    if t.is_empty() {
        match &state.selection {
            Selection::Note(id) => format!("无标题笔记（{}）", short_id(&id)),
            _ => "未保存笔记".to_string(),
        }
    } else {
        t.to_string()
    }
}

/// 宿主退出询问（WM_APP+12）：返回 true 允许退出。
///
/// 退出前检查当前窗口与所有暂存草稿：
/// 1. Dirty 且自动保存开启：尝试保存，失败/冲突时中止退出；
/// 2. 仍存在未保存草稿（自动保存关闭或 Error/冲突）：列出全部草稿，
///    默认「取消」（按钮默认是取消），用户显式选择「放弃并退出」才清空草稿并退出；
/// 3. 不擅自回写、不重复弹框（一次汇总询问）。
pub fn on_query_exit(hwnd: HWND) -> bool {
    let (panel_open,) = with_state(hwnd, |st| (st.settings_open || st.about_open || st.prompt || super::model::prompt_open(),))
        .unwrap_or((false,));
    if panel_open {
        with_state(hwnd, |st| {
            settings::close(st);
            st.about_open = false;
        });
        relayout(hwnd);
    }
    // 先对本窗口当前编辑对象按自动保存设置做最后一次保存尝试
    let state = with_state(hwnd, |st| (st.save_state, st.is_external_selected())).unwrap_or((SaveState::Idle, false));
    if state.0 == SaveState::Dirty {
        let auto = with_state(hwnd, |st| {
            if st.is_external_selected() { st.config.external_file_auto_save } else { st.config.note_auto_save }
        })
        .unwrap_or(true);
        if auto {
            if !save_now(hwnd, false) {
                // 保存失败/冲突：中止退出，草稿保留在当前窗口
                return false;
            }
        }
    }
    // 汇总所有未保存草稿（当前 Error/Dirty + 已切走的 pending_drafts）
    let names = with_state(hwnd, |st| collect_drafts(st)).unwrap_or_default();
    if names.is_empty() {
        return true;
    }
    let mut msg = String::from("以下内容尚未保存：\n");
    for (i, name) in names.iter().enumerate().take(12) {
        msg.push_str(&format!("  · {name}\n"));
    }
    if names.len() > 12 {
        msg.push_str(&format!("  …… 以及其余 {} 项\n", names.len() - 12));
    }
    msg.push_str("\n选择「确定」将放弃这些未保存的更改并退出；\n选择「取消」留在花笺继续处理（草稿会保留）。");
    // 用户显式选择「确定（放弃）」时只表示本窗口允许退出；
    // 不清空 pending_drafts、不改 save_state，因为其他窗口仍可能否决退出，
    // 草稿在真正销毁窗口（WM_FORCE_DESTROY）前必须保留。
    confirm_discard_default_cancel(hwnd, &msg)
}

/// 询问是否放弃未保存修改；默认按钮为「取消」（MB_DEFBUTTON2）。
fn confirm_discard_default_cancel(owner: HWND, message: &str) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_DEFBUTTON2, MB_ICONWARNING, MB_OKCANCEL, IDOK,
    };
    let text: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
    let cap: Vec<u16> = "花笺".encode_utf16().chain(std::iter::once(0)).collect();
    let r = unsafe {
        MessageBoxW(owner, text.as_ptr(), cap.as_ptr(), MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2)
    };
    r == IDOK
}

// ---------------------------------------------------------------------------
// 内嵌输入框（模态小循环）
// ---------------------------------------------------------------------------

/// 在浮层中弹出单行输入框并同步等待结果。
pub fn inline_prompt(hwnd: HWND, title: &str, prompt: &str, initial: &str) -> Option<String> {
    let Some(prompt_edit) = super::model::prompt_edit_child(hwnd) else { return None };
    *super::model::PROMPT_UI.lock().unwrap() = Some(super::model::PromptUi {
        title: title.to_string(),
        hint: prompt.to_string(),
    });
    *super::model::PROMPT.lock().unwrap() = Some(super::model::PromptResult {
        value: initial.to_string(),
        confirmed: None,
    });
    with_state(hwnd, |st| st.begin_suppress());
    richedit::set_text(prompt_edit, initial);
    with_state(hwnd, |st| st.end_suppress());
    richedit::set_sel(prompt_edit, 0, initial.encode_utf16().count(), false);
    relayout(hwnd);
    // 模态消息循环：直到用户确定/取消或主窗被关闭
    let mut result: Option<String> = None;
    unsafe {
        let mut msg: windows_sys::Win32::UI::WindowsAndMessaging::MSG = std::mem::zeroed();
        while windows_sys::Win32::UI::WindowsAndMessaging::GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if msg.message == super::model::WM_APP_PROMPT_DONE {
                if let Some(r) = super::model::PROMPT.lock().unwrap().take() {
                    if let Some(v) = r.confirmed {
                        result = if v && !r.value.trim().is_empty() { Some(r.value.trim().to_string()) } else { None };
                    }
                }
                break;
            }
            if msg.message == windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE && msg.hwnd == hwnd {
                break;
            }
            windows_sys::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
            windows_sys::Win32::UI::WindowsAndMessaging::DispatchMessageW(&msg);
        }
    }
    *super::model::PROMPT_UI.lock().unwrap() = None;
    *super::model::PROMPT.lock().unwrap() = None;
    relayout(hwnd);
    result
}

/// 提示框结果写入与通知（由输入子控件子类化回调调用）。
pub fn finish_prompt(owner: HWND, confirmed: bool, value: String) {
    if !super::model::prompt_open() {
        return;
    }
    if let Ok(mut guard) = super::model::PROMPT.lock() {
        if let Some(r) = guard.as_mut() {
            r.value = value;
            r.confirmed = Some(confirmed);
        }
    }
    unsafe {
        PostMessageW(owner, super::model::WM_APP_PROMPT_DONE, 0, 0);
    }
}

/// 正文回车时缩进/续行（Tab 键在 RichEdit 中插入缩进由 `WM_KEYDOWN` 处理）。
pub fn on_body_keydown(hwnd: HWND, vk: u32) -> bool {
    if vk != 0x09 {
        return false;
    }
    let body = with_state(hwnd, |st| st.body_hwnd).unwrap_or(std::ptr::null_mut());
    if body.is_null() {
        return false;
    }
    let width = with_state(hwnd, |st| st.config.tab_indent_size.clamp(1, 8)).unwrap_or(4);
    let spaces = " ".repeat(width as usize);
    with_state(hwnd, |st| st.begin_suppress());
    richedit::replace_sel(body, &spaces);
    with_state(hwnd, |st| st.end_suppress());
    on_body_changed(hwnd);
    true
}

/// 笔记右键菜单：打开、钉为磁贴、导出 Markdown、移动到分类、清理未使用图片、删除。
pub fn show_note_menu(hwnd: HWND, note_id: &str) {
    let (categories, current_category) = with_state(hwnd, |st| {
        let cat = st.notes.iter().find(|n| n.id == note_id).map(|n| n.category.clone()).unwrap_or_default();
        (st.categories.clone(), cat)
    })
    .unwrap_or((Vec::new(), String::new()));
    let mut targets: Vec<String> = Vec::new();
    targets.push(String::new()); // 第 0 项代表“未分类”
    for c in &categories {
        targets.push(c.clone());
    }
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let mut wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(std::iter::once(0)).collect() };
        let open = wide("打开");
        AppendMenuW(menu, 0, super::input::CMD_NOTE_OPEN, open.as_ptr());
        let pin = wide("钉为磁贴");
        AppendMenuW(menu, 0, super::input::CMD_NOTE_PIN, pin.as_ptr());
        let export = wide("导出 Markdown…");
        AppendMenuW(menu, 0, super::input::CMD_NOTE_EXPORT, export.as_ptr());
        let clean = wide("清理未使用图片");
        AppendMenuW(menu, 0, super::input::CMD_NOTE_CLEAN_IMAGES, clean.as_ptr());
        let move_to = wide("移动到分类");
        let sub = CreatePopupMenu();
        let mut labels: Vec<Vec<u16>> = Vec::new();
        for (i, t) in targets.iter().enumerate() {
            let label = if i == 0 { "未分类".to_string() } else { t.clone() };
            let is_current = if i == 0 { current_category.is_empty() } else { label == current_category };
            let w = wide(&label);
            let marked = wide(&format!("{}{}", if is_current { "✓ " } else { "" }, label));
            AppendMenuW(sub, 0, super::input::CMD_CAT_MOVE_BASE + i, marked.as_ptr());
            labels.push(w);
            let _ = label;
        }
        AppendMenuW(menu, 0x10, sub as usize, move_to.as_ptr());
        AppendMenuW(menu, 0x800, 0, std::ptr::null());
        let del = wide("删除笔记");
        AppendMenuW(menu, 0, super::input::CMD_NOTE_DELETE, del.as_ptr());
        let mut pt = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, std::ptr::null());
        DestroyMenu(sub);
        DestroyMenu(menu);
        if cmd != 0 {
            super::input::on_note_menu_command(hwnd, note_id, cmd as usize, &targets);
        }
    }
}

/// 分类右键菜单：新建分类、重命名、删除分类。
pub fn show_category_menu(hwnd: HWND, category: &str) {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(std::iter::once(0)).collect() };
        let new_label = wide("新建分类…");
        let rename = wide("重命名…");
        let delete = wide("删除分类");
        AppendMenuW(menu, 0, super::input::CMD_CAT_NEW, new_label.as_ptr());
        AppendMenuW(menu, 0, super::input::CMD_CAT_RENAME, rename.as_ptr());
        AppendMenuW(menu, 0, super::input::CMD_CAT_DELETE, delete.as_ptr());
        let mut pt = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, std::ptr::null());
        DestroyMenu(menu);
        if cmd != 0 {
            super::input::on_category_menu_command(hwnd, category, cmd as usize);
        }
    }
}

/// 保存当前会话（选中条目、列表滚动、正文首个可见行与光标、未保存草稿、外部文件路径），
/// 供托盘唤起重建主窗时恢复。
pub fn save_session(hwnd: HWND) {
    let saved = with_state(hwnd, |st| {
        // 若仍有未保存草稿（自动保存关闭或保存失败/冲突），并入会话，重建后恢复
        let mut drafts = std::mem::take(&mut st.pending_drafts);
        if (st.save_state == SaveState::Dirty || st.save_state == SaveState::Error)
            && !matches!(st.selection, Selection::None)
        {
            let cur = ops::capture_draft(st);
            drafts.retain(|d| d.selection != cur.selection);
            drafts.push(cur);
        }
        let (first_line, caret) = if !st.body_hwnd.is_null() {
            let line = richedit::first_visible_line(st.body_hwnd);
            let (a, _) = richedit::get_sel(st.body_hwnd);
            (line, a)
        } else {
            (0, 0)
        };
        let selection = if matches!(st.selection, Selection::None) { None } else { Some(st.selection.clone()) };
        super::model::SavedSession {
            selection,
            list_scroll: st.list_scroll,
            body_first_line: first_line,
            caret,
            drafts,
            external_paths: st.external_files.iter().map(|f| f.path.clone()).collect(),
            window_rect: st.window_rect,
        }
    });
    if let Some(saved) = saved {
        if let Ok(mut g) = super::model::SESSION.lock() {
            *g = Some(saved);
        }
    }
}

/// 窗口重建后应用会话中的正文滚动位置与光标。
pub fn apply_restore(hwnd: HWND) {
    let restore = with_state(hwnd, |st| st.pending_restore.take()).flatten();
    let Some((first_line, caret)) = restore else { return };
    let body = with_state(hwnd, |st| st.body_hwnd).unwrap_or(std::ptr::null_mut());
    if body.is_null() {
        return;
    }
    let text = with_state(hwnd, |st| st.content_text.clone()).unwrap_or_default();
    let len = text.encode_utf16().count();
    richedit::set_caret(body, caret.min(len));
    richedit::scroll_to_line(body, first_line);
    // 同步把预览定位到同一可见位置
    on_body_scrolled(hwnd);
}
