//! Copies what the main monitor shows, including the mouse pointer.

use super::desktop::VisibleDesktop;
use super::rfb::Frame;
use anyhow::{bail, ensure, Result};
use std::ptr::{null, null_mut};
use std::time::Duration;
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC,
    HGDIOBJ, SRCCOPY,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, GetCursorInfo, GetIconInfo, GetSystemMetrics, CURSORINFO, CURSOR_SHOWING,
    DI_NORMAL, ICONINFO, SM_CXSCREEN, SM_CYSCREEN,
};

const SWITCH_RETRIES: u32 = 10;
const SWITCH_WAIT: Duration = Duration::from_millis(100);

pub struct Capture {
    desktop: VisibleDesktop,
    picture: Option<Picture>,
}

impl Capture {
    pub fn open() -> Result<Self> {
        Ok(Self {
            desktop: VisibleDesktop::new(),
            picture: None,
        })
    }

    /// Reading fails for a moment while Windows switches desktops, as it does
    /// when the user unlocks the screen.
    pub fn frame(&mut self) -> Result<Frame> {
        for _ in 0..SWITCH_RETRIES {
            if let Ok(frame) = self.try_frame() {
                return Ok(frame);
            }
            self.picture = None;
            std::thread::sleep(SWITCH_WAIT);
        }
        self.try_frame()
    }

    fn try_frame(&mut self) -> Result<Frame> {
        self.desktop.follow()?;
        // SAFETY: plain queries.
        let size = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        ensure!(size.0 > 0 && size.1 > 0, "no monitor is active");
        if self.picture.as_ref().map(|picture| picture.size) != Some(size) {
            self.picture = None;
            self.picture = Some(Picture::new(size)?);
        }
        match &self.picture {
            Some(picture) => picture.copy_screen(),
            None => bail!("no memory for a picture"),
        }
    }
}

/// The whole screen's device context, released when dropped.
struct ScreenContext(HDC);

impl ScreenContext {
    fn open() -> Result<Self> {
        // SAFETY: released in `drop`.
        let context = unsafe { GetDC(null_mut()) };
        ensure!(!context.is_null(), "Windows does not share its screen");
        Ok(Self(context))
    }
}

impl Drop for ScreenContext {
    fn drop(&mut self) {
        // SAFETY: obtained by `open` on this thread.
        unsafe { ReleaseDC(null_mut(), self.0) };
    }
}

/// Memory that Windows can draw into and this process can read.
struct Picture {
    size: (i32, i32),
    context: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    pixels: *const u8,
}

impl Picture {
    fn new(size: (i32, i32)) -> Result<Self> {
        let screen = ScreenContext::open()?;
        let layout = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.0,
                // Negative: the first row is the top one.
                biHeight: -size.1,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: every handle is checked, and freed here or in `drop`.
        unsafe {
            let context = CreateCompatibleDC(screen.0);
            ensure!(!context.is_null(), "no memory for a picture");
            let mut pixels = null_mut();
            let bitmap = CreateDIBSection(
                screen.0,
                &layout,
                DIB_RGB_COLORS,
                &mut pixels,
                null_mut(),
                0,
            );
            if bitmap.is_null() || pixels.is_null() {
                DeleteDC(context);
                bail!("no memory for a picture");
            }
            Ok(Self {
                size,
                context,
                bitmap,
                previous: SelectObject(context, bitmap),
                pixels: pixels.cast(),
            })
        }
    }

    fn copy_screen(&self) -> Result<Frame> {
        let screen = ScreenContext::open()?;
        let (width, height) = self.size;
        // SAFETY: both contexts are valid and `width` by `height` fits the bitmap.
        let copied = unsafe { BitBlt(self.context, 0, 0, width, height, screen.0, 0, 0, SRCCOPY) };
        if copied == 0 {
            // SAFETY: plain query.
            bail!("Windows refused to copy the screen (error {})", unsafe {
                GetLastError()
            });
        }
        self.draw_pointer();
        let length = width as usize * height as usize * 4;
        // SAFETY: the bitmap holds 32 bits per pixel without padding, lives as
        // long as `self`, and GdiFlush finished all drawing into it.
        let bgrx = unsafe {
            GdiFlush();
            std::slice::from_raw_parts(self.pixels, length)
        };
        let mut pixels = Vec::with_capacity(length);
        for [blue, green, red, _] in bgrx.as_chunks::<4>().0 {
            pixels.extend_from_slice(&[*red, *green, *blue, 255]);
        }
        Ok(Frame {
            width: width as u32,
            height: height as u32,
            pixels,
        })
    }

    /// Windows leaves the pointer out of the copy. A pointer that cannot be
    /// drawn is not worth losing the picture for.
    fn draw_pointer(&self) {
        // SAFETY: the structures are sized as Windows requires, and the two
        // bitmaps GetIconInfo creates are deleted.
        unsafe {
            let mut pointer = CURSORINFO {
                cbSize: size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            if GetCursorInfo(&mut pointer) == 0 || pointer.flags & CURSOR_SHOWING == 0 {
                return;
            }
            let mut icon = ICONINFO::default();
            if GetIconInfo(pointer.hCursor, &mut icon) == 0 {
                return;
            }
            DrawIconEx(
                self.context,
                pointer.ptScreenPos.x - icon.xHotspot as i32,
                pointer.ptScreenPos.y - icon.yHotspot as i32,
                pointer.hCursor,
                0,
                0,
                0,
                null_mut(),
                DI_NORMAL,
            );
            for bitmap in [icon.hbmMask, icon.hbmColor] {
                if !bitmap.is_null() {
                    DeleteObject(bitmap);
                }
            }
        }
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        // SAFETY: created by `new`; the bitmap is deselected before deletion.
        unsafe {
            SelectObject(self.context, self.previous);
            DeleteObject(self.bitmap);
            DeleteDC(self.context);
        }
        self.pixels = null();
    }
}
