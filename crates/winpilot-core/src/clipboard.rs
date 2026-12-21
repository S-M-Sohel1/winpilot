//! Reading and writing the clipboard: text, files and pictures.

use anyhow::{Result, anyhow, bail};
use image::RgbImage;
use std::ffi::c_void;
use std::path::PathBuf;
use std::time::Duration;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::Graphics::Gdi::{BI_RGB, BITMAPINFOHEADER};
use windows::Win32::System::DataExchange::{
    CloseClipboard, CountClipboardFormats, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::Shell::{DROPFILES, DragQueryFileW, HDROP};
use windows::core::w;

/// Longest text `read` returns.
const MAX_TEXT: usize = 20_000;

/// What the clipboard holds.
pub enum Content {
    Text { text: String, cut: bool },
    Files(Vec<String>),
    Image { width: i32, height: i32 },
    /// Something an app marked as private, like a password from a password manager.
    Private,
    Empty,
    Other,
}

/// Keeps the clipboard open while alive.
struct Open;

impl Open {
    fn new() -> Result<Self> {
        // Another app may hold it for a moment.
        for _ in 0..20 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(Open);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        bail!("another app is holding the clipboard; try again")
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn has(format: u32) -> bool {
    unsafe { IsClipboardFormatAvailable(format) }.is_ok()
}

pub fn read() -> Result<Content> {
    let _open = Open::new()?;
    unsafe {
        // Password managers tag what they copy so clipboard tools leave it alone.
        let private = RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"));
        if private != 0 && has(private) {
            return Ok(Content::Private);
        }
        if has(CF_HDROP.0 as u32) {
            let drop = HDROP(GetClipboardData(CF_HDROP.0 as u32)?.0);
            let n = DragQueryFileW(drop, u32::MAX, None);
            let mut files = Vec::new();
            for i in 0..n {
                let len = DragQueryFileW(drop, i, None) as usize;
                let mut buf = vec![0u16; len + 1];
                DragQueryFileW(drop, i, Some(&mut buf));
                files.push(String::from_utf16_lossy(&buf[..len]));
            }
            return Ok(Content::Files(files));
        }
        if has(CF_UNICODETEXT.0 as u32) {
            let g = HGLOBAL(GetClipboardData(CF_UNICODETEXT.0 as u32)?.0);
            let p = GlobalLock(g) as *const u16;
            if p.is_null() {
                bail!("couldn't read the clipboard text");
            }
            let units = std::slice::from_raw_parts(p, GlobalSize(g) / 2);
            let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
            let all = String::from_utf16_lossy(&units[..end]);
            let _ = GlobalUnlock(g);
            let cut = all.chars().count() > MAX_TEXT;
            let text = if cut { all.chars().take(MAX_TEXT).collect() } else { all };
            return Ok(Content::Text { text, cut });
        }
        if has(CF_DIB.0 as u32) {
            let g = HGLOBAL(GetClipboardData(CF_DIB.0 as u32)?.0);
            let p = GlobalLock(g) as *const BITMAPINFOHEADER;
            if p.is_null() {
                bail!("couldn't read the clipboard picture");
            }
            let h = std::ptr::read_unaligned(p);
            let _ = GlobalUnlock(g);
            return Ok(Content::Image { width: h.biWidth, height: h.biHeight.abs() });
        }
        Ok(if CountClipboardFormats() == 0 { Content::Empty } else { Content::Other })
    }
}

/// Replaces the clipboard with one format holding `bytes`.
fn put(format: u32, bytes: &[u8]) -> Result<()> {
    let _open = Open::new()?;
    unsafe {
        EmptyClipboard()?;
        let g = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let p = GlobalLock(g);
        if p.is_null() {
            let _ = GlobalFree(Some(g));
            bail!("out of memory for the clipboard");
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len());
        let _ = GlobalUnlock(g);
        if let Err(e) = SetClipboardData(format, Some(HANDLE(g.0))) {
            // Still ours only if Windows didn't take it.
            let _ = GlobalFree(Some(g));
            return Err(anyhow!("Windows didn't take the clipboard data: {e}"));
        }
    }
    Ok(())
}

pub fn write_text(text: &str) -> Result<()> {
    let bytes: Vec<u8> = text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    put(CF_UNICODETEXT.0 as u32, &bytes)
}

/// Copies files the way Explorer does, so pasting attaches or copies them.
pub fn write_files(paths: &[PathBuf]) -> Result<()> {
    let head = DROPFILES { pFiles: size_of::<DROPFILES>() as u32, fWide: true.into(), ..Default::default() };
    let mut bytes = unsafe { std::slice::from_raw_parts(&head as *const DROPFILES as *const u8, size_of::<DROPFILES>()) }.to_vec();
    for p in paths {
        bytes.extend(p.as_os_str().to_string_lossy().encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
    }
    bytes.extend([0, 0]);
    put(CF_HDROP.0 as u32, &bytes)
}

/// Puts a picture on the clipboard, as a copied image (24-bit, bottom-up rows).
pub fn write_image(img: &RgbImage) -> Result<()> {
    let (w, h) = img.dimensions();
    let stride = (w as usize * 3).div_ceil(4) * 4;
    let head = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w as i32,
        biHeight: h as i32,
        biPlanes: 1,
        biBitCount: 24,
        biCompression: BI_RGB.0,
        biSizeImage: (stride * h as usize) as u32,
        ..Default::default()
    };
    let mut bytes = unsafe {
        std::slice::from_raw_parts(&head as *const BITMAPINFOHEADER as *const c_void as *const u8, size_of::<BITMAPINFOHEADER>())
    }
    .to_vec();
    for y in (0..h).rev() {
        let start = bytes.len();
        for x in 0..w {
            let p = img.get_pixel(x, y).0;
            bytes.extend([p[2], p[1], p[0]]);
        }
        bytes.resize(start + stride, 0);
    }
    put(CF_DIB.0 as u32, &bytes)
}
