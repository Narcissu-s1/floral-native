use windows_sys::Win32::Foundation::SIZE;
use windows_sys::Win32::Graphics::Gdi::{
    CreateFontIndirectW, DeleteObject, GetCurrentObject, GetGlyphIndicesW, GetObjectW,
    GetTextExtentPoint32W, SelectObject, TextOutW, DEFAULT_CHARSET, GGI_MARK_NONEXISTING_GLYPHS,
    HDC, HFONT, LOGFONTW, OBJ_FONT,
};

fn missing(dc: HDC, unit: u16) -> bool {
    let mut glyph = 0;
    let count = unsafe { GetGlyphIndicesW(dc, &unit, 1, &mut glyph, GGI_MARK_NONEXISTING_GLYPHS) };
    count == 1 && glyph == u16::MAX
}

fn symbol_font(dc: HDC) -> HFONT {
    let mut font = LOGFONTW::default();
    unsafe {
        let selected = GetCurrentObject(dc, OBJ_FONT as u32);
        let size = std::mem::size_of::<LOGFONTW>() as i32;
        if GetObjectW(selected, size, (&mut font as *mut LOGFONTW).cast()) != size {
            return std::ptr::null_mut();
        }
        font.lfCharSet = DEFAULT_CHARSET;
        font.lfFaceName.fill(0);
        for (slot, unit) in font
            .lfFaceName
            .iter_mut()
            .zip("Segoe UI Symbol".encode_utf16())
        {
            *slot = unit;
        }
        CreateFontIndirectW(&font)
    }
}

pub fn measure(dc: HDC, text: &[u16]) -> i32 {
    runs(dc, text, |_, _, _| {})
}

pub fn draw(dc: HDC, text: &[u16], x: i32, y: i32, line_height: Option<i32>) {
    runs(dc, text, |part, offset, height| {
        let top = y + line_height.map_or(0, |line| (line - height) / 2);
        unsafe { TextOutW(dc, x + offset, top, part.as_ptr(), part.len() as i32) };
    });
}

// 测宽和绘制必须使用相同的分段。只接管独立的常用符号，组合序列交给系统。
fn runs(dc: HDC, text: &[u16], mut paint: impl FnMut(&[u16], i32, i32)) -> i32 {
    let mut width = 0;
    let mut emit = |part: &[u16]| {
        if !part.is_empty() {
            let mut size = SIZE::default();
            unsafe { GetTextExtentPoint32W(dc, part.as_ptr(), part.len() as i32, &mut size) };
            paint(part, width, size.cy);
            width += size.cx;
        }
    };
    let mut fallback: HFONT = std::ptr::null_mut();
    let mut start = 0;
    for (i, &unit) in text.iter().enumerate() {
        if !matches!(unit, 0x00a1..=0x00bf | 0x00d7 | 0x00f7 | 0x2010..=0x2bff)
            || matches!(
                text.get(i + 1),
                Some(0xfe00..=0xfe0f | 0x200d | 0x20d0..=0x20ff | 0x0300..=0x036f)
            )
            || (i > 0 && text[i - 1] == 0x200d)
            || !missing(dc, unit)
        {
            continue;
        }
        if fallback.is_null() {
            fallback = symbol_font(dc);
            if fallback.is_null() {
                break;
            }
        }
        emit(&text[start..i]);
        unsafe {
            let old = SelectObject(dc, fallback);
            let supported = !missing(dc, unit);
            if supported {
                emit(&text[i..=i]);
            }
            SelectObject(dc, old);
            start = i + usize::from(supported);
        }
    }
    emit(&text[start..]);
    if !fallback.is_null() {
        unsafe { DeleteObject(fallback) };
    }
    width
}
