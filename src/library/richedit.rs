//! RichEdit 5.0（MsftEdit.dll）子控件的薄封装：创建、字体、设值/取值、选区、
//! 光标位置、滚动与占位提示。
//!
//! 主窗的标题、正文、搜索框都使用 RichEdit，以保留中文输入法合成、撤销/重做、
//! 拖选和系统剪贴板等原生编辑体验。所有函数都在 UI 线程调用。

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    DrawTextW, InvalidateRect, SetBkMode, SetTextColor, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
    TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, LoadLibraryW};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GetClientRect, GetDlgCtrlID, GetWindowTextLengthW, SendMessageW, SetWindowPos,
    SWP_NOACTIVATE, SWP_NOZORDER, WM_GETTEXT, WM_GETTEXTLENGTH, WM_IME_ENDCOMPOSITION,
    WM_IME_STARTCOMPOSITION, WM_NCDESTROY, WM_PAINT, WM_SETTEXT,
};

/// MsftEdit.dll 是否已加载（只加载一次）。
static LOADED: AtomicBool = AtomicBool::new(false);

/// 正文控件当前字号（px），供 set_text 重套行距时按字号等比缩放。
static BODY_FONT_PX: AtomicI32 = AtomicI32::new(14);

// ---- RichEdit 消息常量（windows-sys 未全部导出，这里按 Win32 文档定义） ----
const EM_SETBKGNDCOLOR: u32 = 0x0443;
const EM_SETCHARFORMAT: u32 = 0x0444;
const EM_SETPARAFORMAT: u32 = 0x0447;
const EM_EXGETSEL: u32 = 0x0434;
const EM_EXSETSEL: u32 = 0x0437;
const EM_SETSEL: u32 = 0x00B1;
const EM_REPLACESEL: u32 = 0x00C2;
const EM_SETLIMITTEXT: u32 = 0x00C5;
const EM_GETLINE: u32 = 0x00C4;
const EM_LINEFROMCHAR: u32 = 0x00C9;
const EM_LINEINDEX: u32 = 0x00BB;
const EM_GETFIRSTVISIBLELINE: u32 = 0x00CE;
const EM_LINESCROLL: u32 = 0x00B6;
const EM_SCROLLCARET: u32 = 0x00B7;
const EM_SETCUEBANNER: u32 = 0x1501;
// 编辑消息（用于占位提示子类化时判断文本是否变化）
const WM_KEYDOWN: u32 = 0x0100;
const WM_CHAR: u32 = 0x0102;
const WM_SETFOCUS: u32 = 0x0007;
const WM_KILLFOCUS: u32 = 0x0008;
const WM_CUT: u32 = 0x0300;
const WM_PASTE: u32 = 0x0302;
const WM_CLEAR: u32 = 0x0303;
const WM_UNDO: u32 = 0x0304;
const EM_UNDO: u32 = 0x00C7;
const EM_CANUNDO: u32 = 0x00C6;
// EM_SETTEXTMODE = WM_USER(0x0400) + 89 = 0x0459（0x045A 是 EM_GETTEXTMODE）
const EM_SETTEXTMODE: u32 = 0x0459;
/// 纯文本模式：不保存 RichEdit 格式信息，撤销栈只记录文本编辑。
const TM_PLAINTEXT: usize = 1;
/// 富文本模式：允许段落格式（如原生行距）生效。
const TM_RICHTEXT: usize = 2;
/// 多级撤销：保留完整撤销栈。
const TM_MULTILEVELUNDO: usize = 8;
const EM_REDO: u32 = 0x0454;
const EM_SETEVENTMASK: u32 = 0x0445;
const EM_GETEVENTMASK: u32 = 0x043B;

// 事件掩码
pub const ENM_CHANGE: u32 = 0x1;
pub const ENM_SCROLL: u32 = 0x4;
pub const ENM_SELCHANGE: u32 = 0x80000;
pub const ENM_UPDATE: u32 = 0x2;
const EM_SETMARGINS: u32 = 0x00D3;
const EC_LEFTMARGIN: usize = 0x1;
const EC_RIGHTMARGIN: usize = 0x2;

// 字符格式掩码与效果
const CFM_FACE: u32 = 0x20000000;
const CFM_SIZE: u32 = 0x80000000;
const CFM_BOLD: u32 = 0x00000001;
const CFM_ITALIC: u32 = 0x00000002;
const CFM_COLOR: u32 = 0x40000000;
const CFE_BOLD: u32 = 0x00000001;
const CFE_ITALIC: u32 = 0x00000002;
const SCF_ALL: usize = 0x0004;
const SCF_SELECTION: usize = 0x0001;

/// CHARFORMAT2W 结构（严格按 Win32 richedit.h 布局，共 116 字节）。
/// 字段顺序不可随意调整：szFaceName 位于偏移 26，wWeight 位于偏移 90。
#[repr(C)]
struct CharFormat2W {
    cb_size: u32,
    dw_mask: u32,
    dw_effects: u32,
    y_height: i32,
    y_offset: i32,
    cr_text_color: u32,
    b_char_set: u8,
    b_pitch_and_family: u8,
    sz_face_name: [u16; 32],
    w_weight: u16,
    s_spacing: i16,
    cr_back_color: u32,
    lcid: u32,
    dw_reserved: u32,
    s_style: i16,
    w_kerning: u16,
    b_underline_type: u8,
    b_underline_color: u8,
    b_strikeout_type: u8,
    b_rev_author: u8,
}

const _: () = assert!(std::mem::size_of::<CharFormat2W>() == 116);

// ---- 段落格式（行距） ----
/// 段落格式掩码：行距。
const PFM_LINESPACING: u32 = 0x0000_0100;
/// 行距规则 4：精确行高（dyLineSpacing 以缇为单位）。
const LINE_SPACING_EXACT: u8 = 4;
/// 正文 14px 字号对应的行距：26px = 390 缇（96 DPI 下 1px = 15 缇）。
const BODY_LINE_TWIPS_AT_14PX: f64 = 390.0;
/// 行距等比缩放的基准字号（px）。
const BODY_BASE_FONT_PX: f64 = 14.0;

/// PARAFORMAT2W 结构（严格按 Win32 richedit.h 布局，共 188 字节）。
/// 仅使用行距相关字段，其余字段保持 0。
#[derive(Default, Clone, Copy)]
#[repr(C)]
struct ParaFormat2W {
    cb_size: u32,
    dw_mask: u32,
    w_numbering: u16,
    w_effects: u16,
    dx_start_indent: i32,
    dx_right_indent: i32,
    dx_offset: i32,
    w_alignment: u16,
    c_tab_count: i16,
    rgx_tabs: [i32; 32],
    dy_space_before: i32,
    dy_space_after: i32,
    dy_line_spacing: i32,
    s_style: i16,
    b_line_spacing_rule: u8,
    b_outline_level: u8,
    w_shading_weight: u16,
    w_shading_style: u16,
    w_numbering_start: u16,
    w_numbering_style: u16,
    w_numbering_tab: u16,
    w_border_space: u16,
    w_border_width: u16,
    w_borders: u16,
}

const _: () = assert!(std::mem::size_of::<ParaFormat2W>() == 188);

// 选区结构
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct CharRange {
    cp_min: i32,
    cp_max: i32,
}

/// 确保 MsftEdit.dll 已加载；失败返回 false。
pub fn ensure_library() -> bool {
    if LOADED.load(Ordering::Acquire) {
        return true;
    }
    let name: Vec<u16> = "MsftEdit.dll".encode_utf16().chain(std::iter::once(0)).collect();
    let ok = unsafe { !LoadLibraryW(name.as_ptr()).is_null() };
    if ok {
        LOADED.store(true, Ordering::Release);
    }
    ok
}

/// 创建 RichEdit 子控件。
///
/// - `multiline`：true 为多行正文/搜索框，false 为单行标题
/// - `border`：是否带细边框（WS_BORDER）
pub fn create(parent: HWND, id: usize, multiline: bool, border: bool) -> HWND {
    if !ensure_library() {
        return std::ptr::null_mut();
    }
    let class: Vec<u16> = "RICHEDIT50W".encode_utf16().chain(std::iter::once(0)).collect();
    let mut style: u32 = (windows_sys::Win32::UI::WindowsAndMessaging::WS_CHILD
        | windows_sys::Win32::UI::WindowsAndMessaging::WS_CLIPSIBLINGS
        | windows_sys::Win32::UI::WindowsAndMessaging::WS_VISIBLE
        | windows_sys::Win32::UI::WindowsAndMessaging::WS_TABSTOP) as u32;
    if multiline {
        style |= (windows_sys::Win32::UI::WindowsAndMessaging::ES_MULTILINE
            | windows_sys::Win32::UI::WindowsAndMessaging::ES_AUTOVSCROLL
            | windows_sys::Win32::UI::WindowsAndMessaging::ES_WANTRETURN
            | windows_sys::Win32::UI::WindowsAndMessaging::ES_NOHIDESEL) as u32;
    } else {
        style |= windows_sys::Win32::UI::WindowsAndMessaging::ES_AUTOHSCROLL as u32;
    }
    if border {
        style |= windows_sys::Win32::UI::WindowsAndMessaging::WS_BORDER;
    }
    let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            std::ptr::null(),
            style,
            0,
            0,
            100,
            30,
            parent,
            id as windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
            hinstance,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        return hwnd;
    }
    unsafe {
        // 去掉自动项目符号/自动编号等自动更正行为，保留撤销与输入法
        SendMessageW(hwnd, EM_SETLIMITTEXT, 0x7FFF_FFFE, 0);
        // 正文（ID_BODY）使用富文本模式，EM_SETPARAFORMAT 设置原生段落行距才会生效；
        // 磁盘仍按纯文本保存，粘贴/拖放由主窗按纯文本处理，避免 RTF 格式进入正文。
        // 标题、搜索等其余控件保持纯文本模式：撤销栈只记录文本编辑。
        let text_mode = if id == super::model::ID_BODY {
            TM_RICHTEXT | TM_MULTILEVELUNDO
        } else {
            TM_PLAINTEXT | TM_MULTILEVELUNDO
        };
        SendMessageW(hwnd, EM_SETTEXTMODE, text_mode, 0);
        // 启用滚动、选区变更、文本变化事件通知
        let mask = SendMessageW(hwnd, EM_GETEVENTMASK, 0, 0) as u32;
        SendMessageW(hwnd, EM_SETEVENTMASK, 0, (mask | ENM_CHANGE | ENM_SCROLL | ENM_SELCHANGE | ENM_UPDATE) as usize as LPARAM);
        // 搜索框和标题共用空文本提示，输入法组字时不覆盖候选文字。
        if matches!(id, super::model::ID_SEARCH | super::model::ID_TITLE | super::settings::fonts::SEARCH_ID) {
            SetWindowSubclass(hwnd, Some(cue_subclass_proc), CUE_SUBCLASS_ID, 0);
        }
    }
    hwnd
}

/// 设置控件背景色（0xRRGGBB，内部转换为 COLORREF）。
pub fn set_background(hwnd: HWND, hex: u32) {
    if hwnd.is_null() {
        return;
    }
    let colorref = (hex & 0xFF) << 16 | (hex & 0xFF00) | ((hex >> 16) & 0xFF);
    unsafe {
        SendMessageW(hwnd, EM_SETBKGNDCOLOR, 0, colorref as LPARAM);
    }
}

/// 设置整体字符格式：字体名、像素高度、字重、斜体、颜色。
pub fn set_font(hwnd: HWND, face: &str, size_px: i32, weight: i32, italic: bool, color_hex: u32) {
    if hwnd.is_null() {
        return;
    }
    let mut cf = CharFormat2W {
        cb_size: std::mem::size_of::<CharFormat2W>() as u32,
        dw_mask: CFM_FACE | CFM_SIZE | CFM_BOLD | CFM_ITALIC | CFM_COLOR,
        dw_effects: 0,
        // 像素 → 缇：1px = 15 twips（按 96 DPI 逻辑字号，RichEdit 按窗口 DPI 缩放）
        y_height: size_px.max(1) * 15,
        y_offset: 0,
        cr_text_color: (color_hex & 0xFF) << 16 | (color_hex & 0xFF00) | ((color_hex >> 16) & 0xFF),
        b_char_set: 1, // DEFAULT_CHARSET
        b_pitch_and_family: 0,
        sz_face_name: [0; 32],
        w_weight: weight.clamp(0, 1000) as u16,
        s_spacing: 0,
        cr_back_color: 0,
        lcid: 0,
        dw_reserved: 0,
        s_style: 0,
        w_kerning: 0,
        b_underline_type: 0,
        b_underline_color: 0,
        b_strikeout_type: 0,
        b_rev_author: 0,
    };
    for (i, ch) in face.encode_utf16().take(31).enumerate() {
        cf.sz_face_name[i] = ch;
    }
    if weight >= 600 {
        cf.dw_effects |= CFE_BOLD;
    }
    if italic {
        cf.dw_effects |= CFE_ITALIC;
    }
    unsafe {
        SendMessageW(hwnd, EM_SETCHARFORMAT, SCF_ALL, &cf as *const _ as LPARAM);
        // 同时设置默认格式，使后续输入的文本沿用
        SendMessageW(hwnd, EM_SETCHARFORMAT, 0, &cf as *const _ as LPARAM);
    }
    if is_body_ctrl(hwnd) {
        // 记录正文字号供 set_text 使用，并按字号等比设置原生段落行距
        BODY_FONT_PX.store(size_px.max(1), Ordering::Relaxed);
        apply_line_spacing(hwnd, size_px);
    }
}

/// 设置段落左右/首行缩进（以缇为单位）。RichEdit 需要先全选再设置段落格式。
pub fn set_margins(hwnd: HWND, left_px: i32, right_px: i32) {
    if hwnd.is_null() {
        return;
    }
    // 用 EM_SETMARGINS(EC_LEFTMARGIN|EC_RIGHTMARGIN) 设置控件边距
    let l = (left_px.max(0) as usize) & 0xFFFF;
    let r = ((right_px.max(0) as usize) & 0xFFFF) << 16;
    unsafe {
        SendMessageW(hwnd, EM_SETMARGINS, EC_LEFTMARGIN | EC_RIGHTMARGIN, (l | r) as LPARAM);
    }
}

/// 设置占位提示文字（编辑框为空时显示）。
///
/// RichEdit 5.0 在普通窗口上不绘制 EM_SETCUEBANNER；搜索框的占位由
/// `cue_subclass_proc` 在 WM_PAINT 中按 `crate::locale::tr("搜索笔记…")` 自绘，
/// 这里仅保留消息调用以兼容支持它的环境，不把提示写入控件文本。
pub fn set_cue(hwnd: HWND, text: &str) {
    if hwnd.is_null() {
        return;
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        SendMessageW(hwnd, EM_SETCUEBANNER, 1, wide.as_ptr() as LPARAM);
    }
    refresh(hwnd);
}

/// 子类化 ID（区分主窗自己的子类化）。
const CUE_SUBCLASS_ID: usize = 0x43554531;

/// 输入法是否正在合成（合成期间隐藏占位，避免与合成串重叠）。
static CUE_COMPOSING: AtomicBool = AtomicBool::new(false);

/// 控件是否处于空状态（没有已输入文本，且没有输入法合成中的内容）。
fn cue_is_empty(hwnd: HWND) -> bool {
    if CUE_COMPOSING.load(Ordering::Relaxed) {
        return false;
    }
    // WM_GETTEXT 只包含已提交文本；合成中的文本由 IME 绘制，不算已输入
    unsafe { GetWindowTextLengthW(hwnd) == 0 }
}

/// 会改变文本或影响光标绘制的消息：处理完后整块重绘，避免占位残影。
fn cue_needs_repaint(msg: u32) -> bool {
    matches!(
        msg,
        WM_SETTEXT
            | EM_REPLACESEL
            | EM_UNDO
            | EM_REDO
            | WM_CHAR
            | WM_KEYDOWN
            | WM_PASTE
            | WM_CUT
            | WM_CLEAR
            | WM_UNDO
            | WM_SETFOCUS
            | WM_KILLFOCUS
    )
}

/// 搜索框占位提示子类化过程：控件为空时在客户区绘制淡灰色占位文字。
///
/// - 只拦截 WM_PAINT 做附加绘制，原 RichEdit 绘制照常由 DefSubclassProc 完成；
/// - 文本变化消息处理后整块重绘，保证输入/删除后占位立即消失或恢复、无残影；
/// - WM_IME_STARTCOMPOSITION / ENDCOMPOSITION 期间隐藏占位；
/// - WM_NCDESTROY 时移除子类化。
unsafe extern "system" fn cue_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _ref_data: usize,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            // 先让 RichEdit 绘制自身（空文本时即绘制背景）
            let result = DefSubclassProc(hwnd, msg, wparam, lparam);
            if cue_is_empty(hwnd) {
                let cue = match GetDlgCtrlID(hwnd) as usize {
                    super::model::ID_TITLE => "无标题笔记",
                    super::settings::fonts::SEARCH_ID => "搜索字体…",
                    _ => "搜索笔记…",
                };
                draw_cue(hwnd, crate::locale::tr(cue));
            }
            result
        }
        WM_IME_STARTCOMPOSITION => {
            CUE_COMPOSING.store(true, Ordering::Relaxed);
            let result = DefSubclassProc(hwnd, msg, wparam, lparam);
            InvalidateRect(hwnd, std::ptr::null(), 0);
            result
        }
        WM_IME_ENDCOMPOSITION => {
            let result = DefSubclassProc(hwnd, msg, wparam, lparam);
            CUE_COMPOSING.store(false, Ordering::Relaxed);
            InvalidateRect(hwnd, std::ptr::null(), 0);
            result
        }
        WM_NCDESTROY => {
            RemoveWindowSubclass(hwnd, Some(cue_subclass_proc), CUE_SUBCLASS_ID);
            DefSubclassProc(hwnd, msg, wparam, lparam)
        }
        _ => {
            let result = DefSubclassProc(hwnd, msg, wparam, lparam);
            if cue_needs_repaint(msg) {
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            result
        }
    }
}

/// 在空搜索框内绘制占位文字：左对齐、垂直居中、淡灰色。
///
/// 调用时机在 DefSubclassProc 处理完 WM_PAINT 之后：此时 RichEdit 已绘制背景并
/// 校验了更新区，必须用 GetDC 取客户区 DC 才能画在已清空的更新区之外，
/// 否则 BeginPaint 得到的空裁剪区会把占位文字裁掉。
/// 颜色随主题：浅色用 ink_ghost（#b8b8ae），深色用 ink_ghost 深色版（#706d67）；
/// 占位文字沿用对应控件的字族并按窗口 DPI 缩放。
unsafe fn draw_cue(hwnd: HWND, text: &str) {
    let hdc = windows_sys::Win32::Graphics::Gdi::GetDC(hwnd);
    if hdc.is_null() {
        return;
    }
    let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    GetClientRect(hwnd, &mut rc);
    // 左侧留 1px，与输入文字起始位置对齐
    rc.left += 1;
    // 占位文字颜色：与主窗 ink_ghost 一致，按当前主题选择
    let dark = super::model::effective_dark(&crate::shared::config().theme);
    let title = GetDlgCtrlID(hwnd) == super::model::ID_TITLE as i32;
    let hex: u32 = if dark { 0x706d67 } else if title { 0xd5d4ce } else { 0xb8b8ae };
    let colorref = super::util::rgb(hex);
    let size = super::util::scale(if title {19.0} else {12.0}, super::util::dpi_of(hwnd)).max(10);
    let font = if title || is_body_ctrl(hwnd) {
            super::gfx::body_font(size, if title { 700 } else { 400 })
        } else {
            super::gfx::ui_font(size, 400, false)
        };
    let old_font = windows_sys::Win32::Graphics::Gdi::SelectObject(hdc, font.0);
    SetBkMode(hdc, TRANSPARENT as i32);
    SetTextColor(hdc, colorref);
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    let mut draw_rc = rc;
    DrawTextW(
        hdc,
        wide.as_mut_ptr(),
        wide.len() as i32,
        &mut draw_rc,
        DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    windows_sys::Win32::Graphics::Gdi::SelectObject(hdc, old_font);
    // font 离开作用域时自动 DeleteObject
    windows_sys::Win32::Graphics::Gdi::ReleaseDC(hwnd, hdc);
}

/// 读取控件全部文本。
pub fn get_text(hwnd: HWND) -> String {
    if hwnd.is_null() {
        return String::new();
    }
    unsafe {
        let len = SendMessageW(hwnd, WM_GETTEXTLENGTH, 0, 0) as usize;
        let mut buf = vec![0u16; len + 1];
        let copied = SendMessageW(hwnd, WM_GETTEXT, buf.len(), buf.as_mut_ptr() as LPARAM) as usize;
        buf.truncate(copied.min(buf.len()));
        // RichEdit 多行文本使用 \r 作为行分隔，转换为 \n 与 Markdown 文件一致
        String::from_utf16_lossy(&buf).replace("\r\n", "\n").replace('\r', "\n")
    }
}

/// 设置控件全部文本（不触发撤销记录）。
pub fn set_text(hwnd: HWND, text: &str) {
    if hwnd.is_null() {
        return;
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        SendMessageW(hwnd, WM_SETTEXT, 0, wide.as_ptr() as LPARAM);
    }
    // 正文写入后重新套用段落行距（富文本模式下 WM_SETTEXT 会重建段落格式）
    if is_body_ctrl(hwnd) {
        apply_line_spacing(hwnd, BODY_FONT_PX.load(Ordering::Relaxed));
    }
}

/// 判断句柄是否为正文控件（ID_BODY）。
fn is_body_ctrl(hwnd: HWND) -> bool {
    !hwnd.is_null() && unsafe { GetDlgCtrlID(hwnd) == super::model::ID_BODY as i32 }
}

/// 按字号等比计算正文行距（缇）：14px 字号对应 26px（390 缇）。
fn body_line_twips(font_px: i32) -> i32 {
    let px = font_px.max(1) as f64;
    (px * BODY_LINE_TWIPS_AT_14PX / BODY_BASE_FONT_PX).round().max(1.0) as i32
}

/// 为正文设置原生段落行距（仅 ID_BODY 生效）。
///
/// EM_SETPARAFORMAT 只作用于当前选区：这里先全选让所有段落统一套用，
/// 再恢复原选区与首可见行，避免改变光标位置或滚动位置。
fn apply_line_spacing(hwnd: HWND, font_px: i32) {
    if is_body_ctrl(hwnd) { set_line_height(hwnd, body_line_twips(font_px)); }
}

/// 主编辑器和快记共用选区保护机制，行高由各自的排版规格决定。
pub(crate) fn set_line_height(hwnd: HWND, twips: i32) {
    let mut pf = ParaFormat2W {
        cb_size: std::mem::size_of::<ParaFormat2W>() as u32,
        dw_mask: PFM_LINESPACING,
        b_line_spacing_rule: LINE_SPACING_EXACT,
        dy_line_spacing: twips,
        ..Default::default()
    };
    let mut sel = CharRange::default();
    unsafe {
        SendMessageW(hwnd, EM_EXGETSEL, 0, &mut sel as *mut _ as LPARAM);
        let first_line = SendMessageW(hwnd, EM_GETFIRSTVISIBLELINE, 0, 0) as i32;
        SendMessageW(hwnd, EM_SETSEL, 0, -1);
        SendMessageW(hwnd, EM_SETPARAFORMAT, 0, &mut pf as *mut _ as LPARAM);
        SendMessageW(hwnd, EM_EXSETSEL, 0, &mut sel as *mut _ as LPARAM);
        // 恢复滚动位置（全选可能把视图滚到底部）
        let now_line = SendMessageW(hwnd, EM_GETFIRSTVISIBLELINE, 0, 0) as i32;
        let delta = first_line - now_line;
        if delta != 0 {
            SendMessageW(hwnd, EM_LINESCROLL, 0, delta as LPARAM);
        }
    }
}

/// 读取选区（UTF-16 偏移，左≤右）。
pub fn get_sel(hwnd: HWND) -> (usize, usize) {
    if hwnd.is_null() {
        return (0, 0);
    }
    let mut range = CharRange::default();
    unsafe {
        SendMessageW(hwnd, EM_EXGETSEL, 0, &mut range as *mut _ as LPARAM);
    }
    let a = range.cp_min.max(0) as usize;
    let b = range.cp_max.max(0) as usize;
    if a <= b { (a, b) } else { (b, a) }
}

/// 设置选区（UTF-16 偏移）；`scroll` 为 true 时滚动到选区。
pub fn set_sel(hwnd: HWND, start: usize, end: usize, scroll: bool) {
    if hwnd.is_null() {
        return;
    }
    let mut range = CharRange { cp_min: start as i32, cp_max: end as i32 };
    unsafe {
        SendMessageW(hwnd, EM_EXSETSEL, 0, &mut range as *mut _ as LPARAM);
        if scroll {
            SendMessageW(hwnd, EM_SCROLLCARET, 0, 0);
        }
    }
}

/// 各正文入口共用同一组粘贴快捷键，Ctrl+Shift+V 只取文字。
pub fn paste_shortcut(vk: u32, ctrl: bool, shift: bool) -> bool {
    (ctrl && vk == 0x56) || (!ctrl && shift && vk == 0x2d)
}

/// 图片、磁贴追加均需要独占一行。使用控件本身的字符索引，避免手算 CRLF 和代理对。
pub fn needs_newline(hwnd: HWND) -> bool {
    unsafe {
        let mut start = 0u32;
        SendMessageW(hwnd, 0x00b0 /* EM_GETSEL */, &mut start as *mut _ as usize, 0);
        let line = SendMessageW(hwnd, 0x00c9 /* EM_LINEFROMCHAR */, start as usize, 0);
        start > 0 && SendMessageW(hwnd, 0x00bb /* EM_LINEINDEX */, line as usize, 0) != start as isize
    }
}

/// 截图工具或剪贴板监听器可能刚好在读取数据。沿用预览复制的重试上限。
/// 返回成功时，由调用方在处理完句柄后调用 CloseClipboard。
pub fn open_clipboard(hwnd: HWND) -> bool {
    for attempt in 0..5 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if unsafe { windows_sys::Win32::System::DataExchange::OpenClipboard(hwnd) } != 0 {
            return true;
        }
    }
    false
}

/// 只读取 Unicode 纯文本，释放剪贴板后再触发 EN_CHANGE 和自动保存。
/// 直接替换选区，使换行和正文一起撤销，也兼容快记的标准 EDIT 回退控件。
pub fn paste_text(hwnd: HWND, append: bool) {
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, GetClipboardData};
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowLongW, GWL_STYLE, ES_READONLY};

    let mut text = String::new();
    unsafe {
        if hwnd.is_null() || GetWindowLongW(hwnd, GWL_STYLE) & ES_READONLY as i32 != 0
            || !open_clipboard(hwnd) {
            return;
        }
        let handle = GetClipboardData(CF_UNICODETEXT as u32);
        if !handle.is_null() {
            let len = GlobalSize(handle) / 2;
            let ptr = GlobalLock(handle) as *const u16;
            if !ptr.is_null() {
                let units = std::slice::from_raw_parts(ptr, len);
                let end = units.iter().position(|&ch| ch == 0).unwrap_or(len);
                text = String::from_utf16_lossy(&units[..end]);
                GlobalUnlock(handle);
            }
        }
        CloseClipboard();
    }
    if text.is_empty() {
        return;
    }
    if append && !text.starts_with(['\r', '\n']) && needs_newline(hwnd) {
        text.insert_str(0, "\r\n");
    }
    replace_sel(hwnd, &text);
}

/// 用指定文本替换当前选区（可撤销）。
pub fn replace_sel(hwnd: HWND, text: &str) {
    if hwnd.is_null() {
        return;
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        SendMessageW(hwnd, EM_REPLACESEL, 1, wide.as_ptr() as LPARAM);
    }
}

/// 撤销：执行一次 EM_UNDO，返回是否还有可撤销记录（EM_CANUNDO 非零）。
pub fn undo(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }
    unsafe {
        SendMessageW(hwnd, EM_UNDO, 0, 0);
        SendMessageW(hwnd, EM_CANUNDO, 0, 0) != 0
    }
}

/// 当前是否有可撤销记录（EM_CANUNDO）。
pub fn can_undo(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }
    unsafe { SendMessageW(hwnd, EM_CANUNDO, 0, 0) != 0 }
}

/// 重做。
pub fn redo(hwnd: HWND) {
    if !hwnd.is_null() {
        unsafe {
            SendMessageW(hwnd, EM_REDO, 0, 0);
        }
    }
}

/// 光标所在的 0 起行号（UTF-16 文本）。
pub fn caret_line(hwnd: HWND) -> usize {
    if hwnd.is_null() {
        return 0;
    }
    unsafe { SendMessageW(hwnd, EM_LINEFROMCHAR, usize::MAX, 0).max(0) as usize }
}

/// 指定行首在 UTF-16 文本中的索引。
pub fn line_index(hwnd: HWND, line: usize) -> usize {
    if hwnd.is_null() {
        return 0;
    }
    let idx = unsafe { SendMessageW(hwnd, EM_LINEINDEX, line, 0) };
    if idx < 0 { 0 } else { idx as usize }
}

/// 当前第一个可见行的行号。
pub fn first_visible_line(hwnd: HWND) -> usize {
    if hwnd.is_null() {
        return 0;
    }
    unsafe { SendMessageW(hwnd, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as usize }
}

/// 按行滚动（正数向下）。
pub fn scroll_lines(hwnd: HWND, delta: i32) {
    if hwnd.is_null() || delta == 0 {
        return;
    }
    unsafe {
        SendMessageW(hwnd, EM_LINESCROLL, 0, delta as LPARAM);
    }
}

/// 查询指定字符所在的 UTF-16 行号。
pub fn line_from_char(hwnd: HWND, char_index: usize) -> usize {
    if hwnd.is_null() {
        return 0;
    }
    unsafe { SendMessageW(hwnd, EM_LINEFROMCHAR, char_index, 0).max(0) as usize }
}

/// 选择并滚动到指定 UTF-16 字符位置（不改变文本）。
pub fn scroll_to_char(hwnd: HWND, char_index: usize) {
    if hwnd.is_null() {
        return;
    }
    let target_line = line_from_char(hwnd, char_index);
    let first = first_visible_line(hwnd);
    let delta = target_line as i32 - first as i32;
    scroll_lines(hwnd, delta);
}

/// 把指定行滚动到控件可见区顶部（用于恢复滚动位置）。
pub fn scroll_to_line(hwnd: HWND, line: usize) {
    if hwnd.is_null() {
        return;
    }
    let first = first_visible_line(hwnd);
    let delta = line as i32 - first as i32;
    scroll_lines(hwnd, delta);
}

/// 设置光标位置（折叠选区到指定 UTF-16 偏移，不滚动）。
pub fn set_caret(hwnd: HWND, pos: usize) {
    if hwnd.is_null() {
        return;
    }
    set_sel(hwnd, pos, pos, false);
}

/// 让控件得到焦点。
pub fn focus(hwnd: HWND) {
    if !hwnd.is_null() {
        unsafe {
            windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus(hwnd);
        }
    }
}

/// 调整控件位置尺寸。
pub fn place(hwnd: HWND, rc: RECT, show: bool) {
    if hwnd.is_null() {
        return;
    }
    unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            rc.left,
            rc.top,
            (rc.right - rc.left).max(0),
            (rc.bottom - rc.top).max(0),
            SWP_NOZORDER | SWP_NOACTIVATE | if show { 0 } else { windows_sys::Win32::UI::WindowsAndMessaging::SWP_HIDEWINDOW },
        );
    }
}

/// 清理占位：保留 EM_GETLINE 等常量的引用，避免常量在未使用时被误删。
#[allow(dead_code)]
pub fn line_text(hwnd: HWND, line: usize) -> String {
    if hwnd.is_null() {
        return String::new();
    }
    let mut buf = vec![0u16; 1024];
    let n = unsafe { SendMessageW(hwnd, EM_GETLINE, line, buf.as_mut_ptr() as LPARAM) };
    let n = n.max(0) as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

/// 使控件失效并重绘。
pub fn refresh(hwnd: HWND) {
    if hwnd.is_null() {
        return;
    }
    unsafe {
        windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd, std::ptr::null(), 0);
    }
}

/// 供 wndproc 判断用的常量再导出。
pub const _WPARAM_UNUSED: WPARAM = 0;
pub const _LPARAM_UNUSED: LPARAM = 0;
