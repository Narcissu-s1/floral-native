use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateRoundRectRgn, DeleteObject, GetMonitorInfoW, InvalidateRect, MonitorFromPoint,
    SetWindowRgn, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetCapture;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, IsChild, KillTimer, SetTimer, SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER,
};

use super::state::{get_state, rect, rect_contains, with_state, Hot, Surface};
use super::window::{client_rect, window_rect};

pub(super) const TIMER_FOLD: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

fn work_area(point: POINT) -> Option<RECT> {
    let mut info = MONITORINFO::default();
    info.cbSize = size_of::<MONITORINFO>() as u32;
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    (unsafe { GetMonitorInfoW(monitor, &mut info) } != 0).then_some(info.rcWork)
}

fn snap(area: RECT, work: RECT, distance: i32) -> (RECT, Option<Edge>) {
    let width = (area.right - area.left).min(work.right - work.left);
    let height = (area.bottom - area.top).min(work.bottom - work.top);
    let right = work.right - width;
    let bottom = work.bottom - height;
    let mut x = area.left.clamp(work.left, right);
    let mut y = area.top.clamp(work.top, bottom);
    let horizontal = (x - work.left).min(right - x);
    let vertical = (y - work.top).min(bottom - y);
    let left = x - work.left <= right - x;
    let top = y - work.top <= bottom - y;
    if horizontal <= distance {
        x = if left { work.left } else { right };
    }
    if vertical <= distance {
        y = if top { work.top } else { bottom };
    }
    let edge = if horizontal.min(vertical) > distance {
        None
    } else if horizontal <= vertical {
        Some(if left { Edge::Left } else { Edge::Right })
    } else {
        Some(if top { Edge::Top } else { Edge::Bottom })
    };
    (rect(x, y, x + width, y + height), edge)
}

pub(super) fn place(hwnd: HWND, area: RECT, pointer: POINT) {
    let Some(work) = work_area(pointer) else {
        return;
    };
    let dpi = get_state(hwnd, |st| st.dpi).unwrap_or(96);
    let (bounds, edge) = snap(area, work, (16 * dpi / 96) as i32);
    with_state(hwnd, |st| st.dock = edge);
    let current = window_rect(hwnd);
    if (current.left, current.top, current.right, current.bottom)
        != (bounds.left, bounds.top, bounds.right, bounds.bottom)
    {
        unsafe {
            SetWindowPos(
                hwnd,
                null_mut(),
                bounds.left,
                bounds.top,
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

pub(super) fn settle(hwnd: HWND) {
    if get_state(hwnd, |st| st.surface == Surface::Tile && !st.dragging) != Some(true) {
        return;
    }
    reveal(hwnd);
    let area = window_rect(hwnd);
    let center = POINT {
        x: (area.left + area.right) / 2,
        y: (area.top + area.bottom) / 2,
    };
    place(hwnd, area, center);
    schedule(hwnd);
}

pub(super) fn schedule(hwnd: HWND) {
    if get_state(hwnd, |st| {
        st.dock.is_some() && st.handle.is_none() && !st.dragging
    }) == Some(true)
    {
        unsafe { SetTimer(hwnd, TIMER_FOLD, 350, None) };
    }
}

pub(super) fn reveal(hwnd: HWND) -> bool {
    unsafe { KillTimer(hwnd, TIMER_FOLD) };
    let Some(dpi) = with_state(hwnd, |st| st.handle.take().map(|_| st.dpi)).flatten() else {
        return false;
    };
    let area = client_rect(hwnd);
    crate::library::gfx::apply_round_region(hwnd, area.right, area.bottom, (14 * dpi / 96) as i32);
    unsafe { InvalidateRect(hwnd, null_mut(), 0) };
    true
}

pub(super) fn fold(hwnd: HWND) {
    unsafe { KillTimer(hwnd, TIMER_FOLD) };
    let Some((edge, dpi)) = get_state(hwnd, |st| {
        if st.dragging || st.handle.is_some() || st.surface != Surface::Tile {
            return None;
        }
        Some((st.dock?, st.dpi))
    })
    .flatten() else {
        return;
    };
    let mut point = POINT::default();
    let capture = unsafe { GetCapture() };
    if capture == hwnd
        || unsafe { IsChild(hwnd, capture) } != 0
        || unsafe { GetCursorPos(&mut point) } == 0
        || rect_contains(&window_rect(hwnd), point.x, point.y)
    {
        return;
    }

    // 裁剪实际窗口区域，保持正文排版、滚动位置和记忆尺寸不变。
    let area = client_rect(hwnd);
    let (w, h) = (area.right, area.bottom);
    let thickness = (12 * dpi / 96) as i32;
    let half = (38 * dpi / 96) as i32;
    let handle = match edge {
        Edge::Left => rect(0, h / 2 - half, thickness, h / 2 + half),
        Edge::Right => rect(w - thickness, h / 2 - half, w, h / 2 + half),
        Edge::Top => rect(w / 2 - half, 0, w / 2 + half, thickness),
        Edge::Bottom => rect(w / 2 - half, h - thickness, w / 2 + half, h),
    };
    unsafe {
        let region = CreateRoundRectRgn(
            handle.left,
            handle.top,
            handle.right + 1,
            handle.bottom + 1,
            thickness,
            thickness,
        );
        if region.is_null() {
            return;
        }
        with_state(hwnd, |st| {
            st.handle = Some(handle);
            st.hot = Hot::None;
        });
        if SetWindowRgn(hwnd, region, 1) == 0 {
            DeleteObject(region);
            with_state(hwnd, |st| st.handle = None);
        }
        InvalidateRect(hwnd, null_mut(), 0);
    }
}
