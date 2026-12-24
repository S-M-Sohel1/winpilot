//! Window screenshots with PrintWindow (works for covered windows), shrunk and JPEG-encoded.

use anyhow::{Result, anyhow, bail};
use image::{ImageBuffer, Rgb, RgbImage, imageops::FilterType};
use std::ffi::c_void;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    MONITOR_DEFAULTTONEAREST, MonitorFromWindow, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GetDC, GetDIBits, GetWindowDC, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic, PW_RENDERFULLCONTENT};

/// A screenshot plus how to map its pixels back to the screen.
pub struct Shot {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Screen position of the image's top-left pixel.
    pub origin: (i32, i32),
    /// Image pixels per screen pixel (1.0 = not shrunk).
    pub scale: f64,
}

/// Visible bounds of a window (without the invisible resize border).
pub fn frame(hwnd: HWND) -> RECT {
    let mut r = RECT::default();
    unsafe {
        if DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut RECT as *mut c_void, size_of::<RECT>() as u32)
            .is_err()
        {
            let _ = GetWindowRect(hwnd, &mut r);
        }
    }
    r
}

/// A cheap fingerprint of what the screen shows inside `r`, to tell whether something moved.
pub fn fingerprint(r: RECT) -> Option<u64> {
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    if w <= 0 || h <= 0 {
        return None;
    }
    unsafe {
        let sdc = GetDC(None);
        let mdc = CreateCompatibleDC(Some(sdc));
        let bmp = CreateCompatibleBitmap(sdc, w, h);
        let old = SelectObject(mdc, bmp.into());
        let ok = BitBlt(mdc, 0, 0, w, h, Some(sdc), r.left, r.top, SRCCOPY).is_ok();
        SelectObject(mdc, old);
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut px = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(mdc, bmp, 0, h as u32, Some(px.as_mut_ptr() as *mut c_void), &mut info, DIB_RGB_COLORS);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mdc);
        ReleaseDC(None, sdc);
        if !ok || lines == 0 {
            return None;
        }
        // FNV-1a over the pixels.
        Some(px.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x100_0000_01b3)))
    }
}

/// How much Windows enlarges this window as a bitmap: above 1.0 for apps that don't follow the
/// screen's scaling (the window draws at its own size and Windows stretches it), else 1.0.
pub fn bitmap_scale(hwnd: HWND) -> f64 {
    unsafe {
        let own = GetDpiForWindow(hwnd);
        let (mut x, mut y) = (0u32, 0u32);
        if own == 0 || GetDpiForMonitor(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), MDT_EFFECTIVE_DPI, &mut x, &mut y).is_err() {
            return 1.0;
        }
        (x as f64 / own as f64).max(1.0)
    }
}

/// The effective DPI of the monitor a window is on (96 at 100% scaling).
pub fn monitor_dpi(hwnd: HWND) -> u32 {
    let (mut x, mut y) = (0u32, 0u32);
    match unsafe { GetDpiForMonitor(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), MDT_EFFECTIVE_DPI, &mut x, &mut y) } {
        Ok(()) if x > 0 => x,
        _ => 96,
    }
}

/// The window at full size as the user sees it, and the screen position of its top-left pixel.
pub fn grab(hwnd: HWND) -> Result<(RgbImage, (i32, i32))> {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            bail!("the window is minimized; call focus_window first");
        }
        let mut wr = RECT::default();
        GetWindowRect(hwnd, &mut wr)?;
        let (w, h) = (wr.right - wr.left, wr.bottom - wr.top);
        if w <= 0 || h <= 0 {
            bail!("the window has no size");
        }
        let wdc = GetWindowDC(Some(hwnd));
        let mdc = CreateCompatibleDC(Some(wdc));
        let bmp = CreateCompatibleBitmap(wdc, w, h);
        let old = SelectObject(mdc, bmp.into());
        let ok = PrintWindow(hwnd, mdc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        SelectObject(mdc, old);
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down rows
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(mdc, bmp, 0, h as u32, Some(bgra.as_mut_ptr() as *mut c_void), &mut info, DIB_RGB_COLORS);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mdc);
        ReleaseDC(Some(hwnd), wdc);
        if !ok || lines == 0 {
            bail!("Windows couldn't capture this window");
        }

        let mut full: ImageBuffer<Rgb<u8>, _> = ImageBuffer::from_raw(
            w as u32,
            h as u32,
            bgra.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0]]).collect::<Vec<u8>>(),
        )
        .ok_or_else(|| anyhow!("bad capture buffer"))?;
        // Apps that don't follow the screen's scaling draw at their own, smaller size into the top-left
        // corner; stretch that part to the window's real size, as Windows does on screen.
        let k = bitmap_scale(hwnd);
        if k > 1.01 {
            let (lw, lh) = (((w as f64) / k).round().max(1.0) as u32, ((h as f64) / k).round().max(1.0) as u32);
            let part = image::imageops::crop_imm(&full, 0, 0, lw, lh).to_image();
            full = image::imageops::resize(&part, w as u32, h as u32, FilterType::Triangle);
        }

        // Crop the invisible border so image pixels line up with what the user sees.
        let f = frame(hwnd);
        let cx = (f.left - wr.left).clamp(0, w - 1) as u32;
        let cy = (f.top - wr.top).clamp(0, h - 1) as u32;
        let cw = ((f.right - f.left).min(w - cx as i32)).max(1) as u32;
        let ch = ((f.bottom - f.top).min(h - cy as i32)).max(1) as u32;
        let img = image::imageops::crop_imm(&full, cx, cy, cw, ch).to_image();
        if img.pixels().all(|p| p.0 == [0, 0, 0]) {
            bail!("the capture came back black (some apps block screenshots)");
        }
        Ok((img, (wr.left + cx as i32, wr.top + cy as i32)))
    }
}

/// Shrinks a capture to `max_side` and encodes it as JPEG.
pub fn encode(img: &RgbImage, origin: (i32, i32), max_side: u32, quality: u8) -> Result<Shot> {
    {
        let (cw, ch) = img.dimensions();
        let longest = cw.max(ch);
        let (img, scale) = if longest > max_side {
            let s = max_side as f64 / longest as f64;
            let (nw, nh) = (((cw as f64) * s).round().max(1.0) as u32, ((ch as f64) * s).round().max(1.0) as u32);
            (image::imageops::resize(img, nw, nh, FilterType::Triangle), s)
        } else {
            (img.clone(), 1.0)
        };
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality).encode_image(&img)?;
        Ok(Shot { width: img.width(), height: img.height(), jpeg, origin, scale })
    }
}
