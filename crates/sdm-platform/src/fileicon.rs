//! Shell file-type icons (UI redesign R9): the small icon Explorer shows for an extension,
//! as RGBA pixels the UI can draw. Each extension is looked up once and kept.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// A small icon: `width × height` pixels of straight (not premultiplied) RGBA, row by row
/// from the top.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileIcon {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Extensions kept. Past this, odd names are looked up each time instead of growing the
/// cache without bound.
const MAX_CACHED: usize = 512;

/// `"pdf"`, `".PDF"` → `"pdf"`; `""` (no extension) stays `""`. None for something that
/// can't be an extension (a path, spaces, a very long string).
fn normalize(ext: &str) -> Option<String> {
    let e = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    let ok = e.len() <= 16 && e.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '~'));
    ok.then_some(e)
}

/// The shell's small icon for files with extension `ext` ("pdf", ".zip", "" for none), as
/// RGBA. Windows only; None elsewhere, or when the shell has no icon. Cached per extension.
/// The first lookup of an extension asks the shell (a few ms), so call it off the UI thread
/// or once per new extension.
pub fn file_type_icon(ext: &str) -> Option<Arc<FileIcon>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<Arc<FileIcon>>>>> = OnceLock::new();
    let ext = normalize(ext)?;
    let cache = CACHE.get_or_init(Default::default);
    if let Some(hit) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&ext) {
        return hit.clone();
    }
    // Not under the lock: the shell may be slow.
    let icon = lookup(&ext).map(Arc::new);
    let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
    if c.len() < MAX_CACHED {
        c.insert(ext, icon.clone());
    }
    icon
}

/// BGRA rows from a DIB into RGBA. Icons without an alpha channel (every alpha 0) take it
/// from their mask, also read as 32-bit BGRA: black = opaque, white = transparent.
fn bgra_to_rgba(mut px: Vec<u8>, mask: Option<&[u8]>) -> Vec<u8> {
    let has_alpha = px.chunks_exact(4).any(|p| p[3] != 0);
    for (i, p) in px.chunks_exact_mut(4).enumerate() {
        p.swap(0, 2);
        if !has_alpha {
            let transparent = mask.and_then(|m| m.get(i * 4)).is_some_and(|&b| b != 0);
            p[3] = if transparent { 0 } else { 255 };
        }
    }
    px
}

#[cfg(windows)]
fn lookup(ext: &str) -> Option<FileIcon> {
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::UI::Shell::{SHFILEINFOW, SHGFI_ICON, SHGFI_SMALLICON, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW};
    use windows::Win32::UI::WindowsAndMessaging::DestroyIcon;
    use windows::core::HSTRING;
    // USEFILEATTRIBUTES: the file needn't exist; only its name counts.
    let name = if ext.is_empty() { "file".to_string() } else { format!("file.{ext}") };
    let mut info = SHFILEINFOW::default();
    let flags = SHGFI_ICON | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES;
    unsafe {
        // The shell wants COM on the calling thread; undo only what this call started.
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let found = SHGetFileInfoW(&HSTRING::from(name), FILE_ATTRIBUTE_NORMAL, Some(&mut info), size_of::<SHFILEINFOW>() as u32, flags);
        if com.is_ok() {
            CoUninitialize();
        }
        if found == 0 || info.hIcon.is_invalid() {
            return None;
        }
        let icon = win::icon_rgba(info.hIcon);
        let _ = DestroyIcon(info.hIcon);
        icon
    }
}

#[cfg(not(windows))]
fn lookup(_ext: &str) -> Option<FileIcon> {
    None
}

#[cfg(windows)]
mod win {
    use super::{FileIcon, bgra_to_rgba};
    use std::ffi::c_void;
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits, GetObjectW, HBITMAP, HDC, HGDIOBJ,
        ReleaseDC,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetIconInfo, HICON, ICONINFO};

    /// An HICON's colour bitmap as RGBA (monochrome icons, which have none, give None).
    pub(super) unsafe fn icon_rgba(icon: HICON) -> Option<FileIcon> {
        let mut ii = ICONINFO::default();
        unsafe { GetIconInfo(icon, &mut ii) }.ok()?;
        // GetIconInfo hands over copies of both bitmaps: always free them.
        let out = unsafe { read(ii.hbmColor, ii.hbmMask) };
        for b in [ii.hbmColor, ii.hbmMask] {
            if !b.is_invalid() {
                let _ = unsafe { DeleteObject(HGDIOBJ::from(b)) };
            }
        }
        out
    }

    unsafe fn read(color: HBITMAP, mask: HBITMAP) -> Option<FileIcon> {
        if color.is_invalid() {
            return None;
        }
        let mut bm = BITMAP::default();
        let n = unsafe { GetObjectW(HGDIOBJ::from(color), size_of::<BITMAP>() as i32, Some(&mut bm as *mut BITMAP as *mut c_void)) };
        if n == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 || bm.bmWidth > 256 || bm.bmHeight > 256 {
            return None;
        }
        let (w, h) = (bm.bmWidth as u32, bm.bmHeight as u32);
        let hdc = unsafe { GetDC(None) };
        let px = unsafe { dib(hdc, color, w, h) };
        let alpha_mask = if mask.is_invalid() { None } else { unsafe { dib(hdc, mask, w, h) } };
        unsafe { ReleaseDC(None, hdc) };
        Some(FileIcon { width: w, height: h, rgba: bgra_to_rgba(px?, alpha_mask.as_deref()) })
    }

    /// A bitmap as 32-bit top-down BGRA.
    unsafe fn dib(hdc: HDC, bmp: HBITMAP, w: u32, h: u32) -> Option<Vec<u8>> {
        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let lines = unsafe { GetDIBits(hdc, bmp, 0, h, Some(buf.as_mut_ptr() as *mut c_void), &mut bi, DIB_RGB_COLORS) };
        (lines == h as i32).then_some(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions_are_normalized() {
        assert_eq!(normalize(".PDF").as_deref(), Some("pdf"));
        assert_eq!(normalize(" tar-gz ").as_deref(), Some("tar-gz"));
        assert_eq!(normalize("").as_deref(), Some(""));
        assert_eq!(normalize("a/b"), None);
        assert_eq!(normalize("..\\x"), None);
        assert_eq!(normalize("has space"), None);
        assert_eq!(normalize(&"x".repeat(40)), None);
    }

    #[test]
    fn pixels_become_rgba() {
        // Two pixels with alpha: only the channels swap.
        let px = vec![1, 2, 3, 200, 4, 5, 6, 0];
        assert_eq!(bgra_to_rgba(px, None), [3, 2, 1, 200, 6, 5, 4, 0]);
        // No alpha at all: the mask decides (black opaque, white transparent).
        let px = vec![1, 2, 3, 0, 4, 5, 6, 0];
        let mask = [0, 0, 0, 0, 255, 255, 255, 0];
        assert_eq!(bgra_to_rgba(px.clone(), Some(&mask)), [3, 2, 1, 255, 6, 5, 4, 0]);
        // ...and without a mask everything is opaque.
        assert_eq!(bgra_to_rgba(px, None), [3, 2, 1, 255, 6, 5, 4, 255]);
    }

    #[test]
    fn shell_icons_are_cached() {
        let a = file_type_icon("txt");
        if cfg!(windows) {
            let a = a.expect("Windows has an icon for .txt");
            assert!(a.width >= 16 && a.height >= 16, "{}x{}", a.width, a.height);
            assert_eq!(a.rgba.len(), (a.width * a.height * 4) as usize);
            assert!(a.rgba.chunks_exact(4).any(|p| p[3] > 0), "not fully transparent");
            // Same extension, any spelling: the same cached pixels.
            assert!(Arc::ptr_eq(&a, &file_type_icon(".TXT").unwrap()));
            // An unknown extension still gets the generic file icon.
            assert!(file_type_icon("sdmzzq").is_some());
        } else {
            assert!(a.is_none());
        }
        assert!(file_type_icon("a/b").is_none());
    }
}
