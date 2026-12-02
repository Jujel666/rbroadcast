//! Спільна пам'ять між програмою rbroadcast і DLL віртуальної камери.
//!
//! DLL працює всередині служби Windows Frame Server (сесія 0, обліковий запис LOCAL SERVICE),
//! тому використовуємо об'єкт у просторі імен `Global\`. Створює його DLL (служба має
//! привілей SeCreateGlobalPrivilege) з дозволами для всіх, а програма лише відкриває.
//!
//! Формат кадру — NV12 1920x1080 (найсумісніший формат для програм, що читають камеру).
//! Синхронізація — seqlock: лічильник непарний під час запису, парний — коли кадр цілісний.

use std::sync::atomic::{fence, AtomicU64, Ordering};

use rayon::prelude::*;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL, INVALID_HANDLE_VALUE};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP, FILE_MAP_ALL_ACCESS,
    FILE_MAP_READ, FILE_MAP_WRITE,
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

/// Дозволи об'єкта пам'яті кадрів:
/// SYSTEM, LOCAL SERVICE (служба Frame Server з нашою DLL) і адміністратори — повний доступ;
/// інтерактивні користувачі (програма rbroadcast) — лише читання/запис вмісту.
/// Мітка цілісності «середня» з NW+NR: процеси з низькою цілісністю (пісочниці браузерів тощо)
/// не можуть ні читати кадри з камери, ні підміняти їх. `P` — без успадкування чужих ACE.
pub const SDDL: PCWSTR = w!("D:P(A;;GA;;;SY)(A;;GA;;;LS)(A;;GA;;;BA)(A;;GRGW;;;IU)S:(ML;;NWNR;;;ME)");
/// Права, з якими програма відкриває об'єкт (саме їх дає ACE для IU; FILE_MAP_ALL_ACCESS не дасть).
const APP_ACCESS: FILE_MAP = FILE_MAP(FILE_MAP_READ.0 | FILE_MAP_WRITE.0);

impl Shared {
    /// Створює (або відкриває існуючий) об'єкт пам'яті. Викликає DLL.
    pub fn create() -> windows::core::Result<Self> {
        Self::create_named(SHM_NAME)
    }

    /// Те саме з довільною назвою (для тестів дозволів, щоб не зачепити справжню камеру).
    pub fn create_named(name: PCWSTR) -> windows::core::Result<Self> {
        unsafe {
            let mut psd = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(SDDL, SDDL_REVISION_1, &mut psd, None)?;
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
                name,
            );
            // Дескриптор виділено через LocalAlloc — звільняємо (інакше витік на кожну спробу).
            let _ = LocalFree(Some(HLOCAL(psd.0)));
            let handle = handle?;
            let s = Self::map(handle, FILE_MAP_ALL_ACCESS)?;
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
        Self::open_named(SHM_NAME)
    }

    pub fn open_named(name: PCWSTR) -> windows::core::Result<Self> {
        unsafe {
            let handle = OpenFileMappingW(APP_ACCESS.0, false, name)?;
            Self::map(handle, APP_ACCESS)
        }
    }

    unsafe fn map(handle: HANDLE, access: FILE_MAP) -> windows::core::Result<Self> {
        let view = unsafe { MapViewOfFile(handle, access, 0, 0, TOTAL_BYTES) };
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
        fence(Ordering::Release);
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
        // Запис кадру триває ~1 мс; чекаємо до 15 мс, щоб не показати заставку замість кадру.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(15);
        loop {
            let s1 = h.seq.load(Ordering::Acquire);
            if s1 == 0 {
                return false;
            }
            if s1 & 1 == 0 {
                unsafe { std::ptr::copy_nonoverlapping(self.data_ptr(), dst.as_mut_ptr(), FRAME_BYTES) };
                // Читання даних не повинне переміститися після повторної перевірки лічильника.
                fence(Ordering::Acquire);
                if h.seq.load(Ordering::Relaxed) == s1 {
                    let age = now_ms().saturating_sub(h.write_ms.load(Ordering::Acquire));
                    return age <= stale_ms;
                }
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::yield_now();
        }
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
    // Таблиця відповідності стовпців (для масштабування) — одна на весь кадр.
    let xs: Vec<usize> = (0..w).map(|x| if same { x } else { x * sw / w } * 4).collect();
    let luma = |r: i32, g: i32, b: i32| (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255) as u8;
    // Один прохід на пару рядків: Y для обох рядків і UV (середнє 2x2) для них; пари — паралельно.
    y_plane
        .par_chunks_mut(2 * w)
        .zip(uv_plane[..w * h / 2].par_chunks_mut(w))
        .enumerate()
        .for_each(|(py, (yy, uv))| {
            let (y0, y1) = yy.split_at_mut(w);
            let row = |y: usize| {
                let sy = if same { y } else { y * sh / h };
                &src[sy * sw * 4..(sy + 1) * sw * 4]
            };
            let (r0, r1) = (row(py * 2), row(py * 2 + 1));
            if same {
                // Швидкий шлях без масштабування: прості окремі цикли в 16-бітній арифметиці —
                // компілятор векторизує по 16 пікселів (AVX2).
                luma_row(r0, y0);
                luma_row(r1, y1);
                let (p0, _) = r0.as_chunks::<8>();
                let (p1, _) = r1.as_chunks::<8>();
                let (ouv, _) = uv.as_chunks_mut::<2>();
                for ((o, a), b) in ouv.iter_mut().zip(p0).zip(p1) {
                    // Середнє 2×2 (≤ 255), далі зі знаком: |±112·255| + 128 вміщається в i16.
                    let avg = |c: usize| ((a[c] as u16 + a[4 + c] as u16 + b[c] as u16 + b[4 + c] as u16 + 2) >> 2) as i16;
                    let (bl, g, r) = (avg(0), avg(1), avg(2));
                    *o = [
                        (((-38 * r - 74 * g + 112 * bl + 128) >> 8) + 128) as u8,
                        (((112 * r - 94 * g - 18 * bl + 128) >> 8) + 128) as u8,
                    ];
                }
                return;
            }
            for x in (0..w).step_by(2) {
                let mut acc = [0i32; 3];
                for (src_row, out) in [(r0, &mut *y0), (r1, &mut *y1)] {
                    for dx in 0..2 {
                        let i = xs[x + dx];
                        let (r, g, b) = (src_row[i + 2] as i32, src_row[i + 1] as i32, src_row[i] as i32);
                        out[x + dx] = luma(r, g, b);
                        acc[0] += r;
                        acc[1] += g;
                        acc[2] += b;
                    }
                }
                let (r, g, b) = (acc[0] >> 2, acc[1] >> 2, acc[2] >> 2);
                uv[x] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                uv[x + 1] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            }
        });
}

/// Y (BT.601, обмежений діапазон) для рядка BGRA. 66+129+25 = 220; 220·255 + 128 < 65536.
#[inline]
fn luma_row(src: &[u8], out: &mut [u8]) {
    let (px, _) = src.as_chunks::<4>();
    for (o, p) in out.iter_mut().zip(px) {
        *o = (((66 * p[2] as u16 + 129 * p[1] as u16 + 25 * p[0] as u16 + 128) >> 8) + 16) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// cargo test -p rb-vcam --release bench_nv12 -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_nv12() {
        let (w, h) = (WIDTH as usize, HEIGHT as usize);
        let src: Vec<u8> = (0..w * h * 4).map(|i| (i * 13 % 251) as u8).collect();
        let mut dst = vec![0u8; FRAME_BYTES];
        bgra_to_nv12(&src, w, h, &mut dst);
        let t = std::time::Instant::now();
        for _ in 0..60 {
            bgra_to_nv12(&src, w, h, &mut dst);
        }
        println!("nv12 1080p: {:.2} мс", t.elapsed().as_secs_f64() * 1000.0 / 60.0);
    }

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
        // Інший розмір (720p) масштабується без виходу за межі.
        let small = vec![255u8; 1280 * 720 * 4];
        bgra_to_nv12(&small, 1280, 720, &mut dst);
        assert!((dst[FRAME_BYTES - w * h / 2 - 1] as i32 - 235).abs() <= 1);
    }
}
