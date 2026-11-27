//! Спільна пам'ять між програмою rbroadcast і DLL віртуальної камери.
//!
//! DLL працює всередині служби Windows Frame Server (сесія 0, обліковий запис LOCAL SERVICE),
//! тому використовуємо об'єкт у просторі імен `Global\`. Створює його DLL (служба має
//! привілей SeCreateGlobalPrivilege) з дозволами для всіх, а програма лише відкриває.
//!
//! Формат кадру — NV12 1920x1080 (найсумісніший формат для програм, що читають камеру).
//! Синхронізація — seqlock: лічильник непарний під час запису, парний — коли кадр цілісний.

use std::sync::atomic::{AtomicU64, Ordering};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};

pub const SHM_NAME: PCWSTR = w!("Global\\rbroadcast_vcam_v1");
pub const WIDTH: u32 = 1920;
pub const HEIGHT: u32 = 1080;
pub const FPS: u32 = 30;
pub const FRAME_BYTES: usize = (WIDTH * HEIGHT * 3 / 2) as usize;
const MAGIC: u32 = 0x5242_5643; // "RBVC"
const HEADER_BYTES: usize = 64;
const TOTAL_BYTES: usize = HEADER_BYTES + FRAME_BYTES;

#[repr(C)]
struct Header {
    magic: u32,
    version: u32,
    width: u32,
    height: u32,
    seq: AtomicU64,
    /// Час останнього запису, мс від UNIX epoch (однаковий для всіх процесів/сесій).
    write_ms: AtomicU64,
    /// Час останнього читання камерою (DLL) — програма бачить, чи хтось дивиться.
    read_ms: AtomicU64,
    _reserved: [u64; 3],
}

const _: () = assert!(std::mem::size_of::<Header>() == HEADER_BYTES);

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub struct Shared {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

// Доступ до вмісту синхронізується seqlock-ом; самі вказівники можна передавати між потоками.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    /// Створює (або відкриває існуючий) об'єкт пам'яті з дозволами для всіх. Викликає DLL.
    pub fn create() -> windows::core::Result<Self> {
        unsafe {
            // Повний доступ: усі, SYSTEM, LOCAL SERVICE, адміністратори; низька мітка цілісності,
            // щоб звичайна програма (середня цілісність) могла писати.
            let mut psd = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("D:(A;;GA;;;WD)(A;;GA;;;SY)(A;;GA;;;LS)(A;;GA;;;BA)S:(ML;;NW;;;LW)"),
                SDDL_REVISION_1,
                &mut psd,
                None,
            )?;
            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: psd.0,
                bInheritHandle: false.into(),
            };
            let handle = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                Some(&sa),
                PAGE_READWRITE,
                0,
                TOTAL_BYTES as u32,
                SHM_NAME,
            )?;
            let s = Self::map(handle)?;
            let h = s.header_mut();
            if (*h).magic != MAGIC {
                (*h).width = WIDTH;
                (*h).height = HEIGHT;
                (*h).version = 1;
                (*h).magic = MAGIC;
            }
            Ok(s)
        }
    }

    /// Відкриває вже створений об'єкт. Викликає програма (поки камеру ніхто не відкрив —
    /// об'єкта ще немає, тоді просто пробуємо пізніше).
    pub fn open() -> windows::core::Result<Self> {
        unsafe {
            let handle = OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, SHM_NAME)?;
            Self::map(handle)
        }
    }

    unsafe fn map(handle: HANDLE) -> windows::core::Result<Self> {
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, TOTAL_BYTES) };
        if view.Value.is_null() {
            let e = windows::core::Error::from_thread();
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(e);
        }
        Ok(Self { handle, view })
    }

    fn header_mut(&self) -> *mut Header {
        self.view.Value as *mut Header
    }

    fn header(&self) -> &Header {
        unsafe { &*(self.view.Value as *const Header) }
    }

    fn data_ptr(&self) -> *mut u8 {
        unsafe { (self.view.Value as *mut u8).add(HEADER_BYTES) }
    }

    /// Записує NV12-кадр (рівно FRAME_BYTES).
    pub fn write(&self, nv12: &[u8]) {
        if nv12.len() != FRAME_BYTES {
            return;
        }
        let h = self.header();
        h.seq.fetch_add(1, Ordering::AcqRel); // непарний: йде запис
        unsafe { std::ptr::copy_nonoverlapping(nv12.as_ptr(), self.data_ptr(), FRAME_BYTES) };
        h.write_ms.store(now_ms(), Ordering::Release);
        h.seq.fetch_add(1, Ordering::AcqRel); // парний: кадр цілісний
    }

    /// Чи читала камера кадри протягом останніх `within_ms` (тобто чи відкрита вона в якійсь програмі).
    pub fn client_active(&self, within_ms: u64) -> bool {
        let r = self.header().read_ms.load(Ordering::Acquire);
        r != 0 && now_ms().saturating_sub(r) <= within_ms
    }

    /// Читає найсвіжіший цілісний кадр у `dst`. Повертає false, якщо кадрів немає або
    /// програма не пише довше `stale_ms` (тоді DLL покаже заставку).
    pub fn read(&self, dst: &mut [u8], stale_ms: u64) -> bool {
        if dst.len() < FRAME_BYTES {
            return false;
        }
        let h = self.header();
        h.read_ms.store(now_ms(), Ordering::Release);
        for _ in 0..4 {
            let s1 = h.seq.load(Ordering::Acquire);
            if s1 == 0 {
                return false;
            }
            if s1 & 1 == 1 {
                std::thread::yield_now();
                continue;
            }
            unsafe { std::ptr::copy_nonoverlapping(self.data_ptr(), dst.as_mut_ptr(), FRAME_BYTES) };
            let s2 = h.seq.load(Ordering::Acquire);
            if s1 == s2 {
                let age = now_ms().saturating_sub(h.write_ms.load(Ordering::Acquire));
                return age <= stale_ms;
            }
        }
        false
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
        }
    }
}

/// BGRA (будь-якого розміру) -> NV12 WIDTH×HEIGHT, BT.601 limited range.
/// Якщо розмір інший — масштабування найближчим сусідом.
pub fn bgra_to_nv12(src: &[u8], sw: usize, sh: usize, dst: &mut [u8]) {
    let (w, h) = (WIDTH as usize, HEIGHT as usize);
    if dst.len() < FRAME_BYTES || src.len() < sw * sh * 4 {
        return;
    }
    let (y_plane, uv_plane) = dst.split_at_mut(w * h);
    let same = sw == w && sh == h;
    let px = |x: usize, y: usize| -> (i32, i32, i32) {
        let (xx, yy) = if same { (x, y) } else { (x * sw / w, y * sh / h) };
        let i = (yy * sw + xx) * 4;
        (src[i + 2] as i32, src[i + 1] as i32, src[i] as i32)
    };
    for y in 0..h {
        let row = &mut y_plane[y * w..(y + 1) * w];
        for (x, out) in row.iter_mut().enumerate() {
            let (r, g, b) = px(x, y);
            *out = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255) as u8;
        }
    }
    for y in 0..h / 2 {
        let row = &mut uv_plane[y * w..(y + 1) * w];
        for x in 0..w / 2 {
            // Середнє 2x2 для кольоровості.
            let mut acc = (0, 0, 0);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (r, g, b) = px(x * 2 + dx, y * 2 + dy);
                acc.0 += r;
                acc.1 += g;
                acc.2 += b;
            }
            let (r, g, b) = (acc.0 / 4, acc.1 / 4, acc.2 / 4);
            row[x * 2] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            row[x * 2 + 1] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_conversion_known_colors() {
        let (w, h) = (WIDTH as usize, HEIGHT as usize);
        let mut dst = vec![0u8; FRAME_BYTES];
        // Білий
        let white = vec![255u8; w * h * 4];
        bgra_to_nv12(&white, w, h, &mut dst);
        assert!((dst[0] as i32 - 235).abs() <= 1, "Y білого {}", dst[0]);
        assert!((dst[w * h] as i32 - 128).abs() <= 1);
        // Чорний
        let black: Vec<u8> = (0..w * h).flat_map(|_| [0, 0, 0, 255]).collect();
        bgra_to_nv12(&black, w, h, &mut dst);
        assert_eq!(dst[0], 16);
        // Червоний: V має бути високим
        let red: Vec<u8> = (0..w * h).flat_map(|_| [0, 0, 255, 255]).collect();
        bgra_to_nv12(&red, w, h, &mut dst);
        assert!(dst[w * h + 1] > 200, "V червоного {}", dst[w * h + 1]);
    }
}
