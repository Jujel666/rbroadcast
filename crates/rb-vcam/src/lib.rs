//! Віртуальна камера rbroadcast для Windows 11 (MFCreateVirtualCamera).
//!
//! ```text
//! rbroadcast.exe ──NV12──► Global\rbroadcast_vcam_v1 ──► rb_vcam.dll (у службі Frame Server)
//!                                                         └► OBS / Discord / браузер / Teams
//! ```
//! DLL реєструється як COM in-proc сервер (HKLM, потрібні права адміністратора один раз).
//! Програма під час роботи викликає `MFCreateVirtualCamera` — і камера з'являється в системі.

#![allow(non_snake_case)]
// LNK4104 «export should be PRIVATE» для Dll*-функцій — нешкідливе попередження лінкера.
#![allow(linker_messages)]

pub mod shm;

mod activator;
mod source;
mod stream;

use std::ffi::c_void;
use std::sync::atomic::{AtomicPtr, Ordering};

use windows::core::{implement, w, Interface, Ref, Result, BOOL, GUID, HRESULT, PCWSTR};
use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_POINTER, HINSTANCE, HMODULE, S_FALSE, S_OK,
};
use windows::Win32::Media::MediaFoundation::IMFActivate;
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE,
    KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;

/// CLSID нашого джерела камери.
pub const CLSID_VCAM: GUID = GUID::from_u128(0x5b0f5a4e_8d2c_4b7e_9a61_3c7d2e9f4a11);
pub const CLSID_VCAM_STR: &str = "{5B0F5A4E-8D2C-4B7E-9A61-3C7D2E9F4A11}";
const CLSID_KEY: PCWSTR = w!("Software\\Classes\\CLSID\\{5B0F5A4E-8D2C-4B7E-9A61-3C7D2E9F4A11}");
const INPROC_KEY: PCWSTR =
    w!("Software\\Classes\\CLSID\\{5B0F5A4E-8D2C-4B7E-9A61-3C7D2E9F4A11}\\InprocServer32");
pub const CAMERA_NAME: &str = "rbroadcast Camera";

static MODULE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// Папка спільних даних (%ProgramData%\rbroadcast) — Windows може стояти не на диску C:.
pub fn data_dir() -> std::path::PathBuf {
    std::env::var_os("ProgramData")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\ProgramData"))
        .join("rbroadcast")
}

/// Журнал DLL: %ProgramData%\rbroadcast\vcam.log (якщо папка існує і доступна).
pub(crate) fn log(msg: &str) {
    use std::io::Write;
    let path = data_dir().join("vcam.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(path) {
        let _ = writeln!(f, "[{}] pid {} {msg}", shm::now_ms(), std::process::id());
    }
}

#[no_mangle]
extern "system" fn DllMain(hinst: HINSTANCE, reason: u32, _reserved: *mut c_void) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        MODULE.store(hinst.0, Ordering::SeqCst);
    }
    true.into()
}

#[implement(IClassFactory)]
struct ClassFactory;

impl IClassFactory_Impl for ClassFactory_Impl {
    fn CreateInstance(&self, outer: Ref<windows::core::IUnknown>, riid: *const GUID, ppv: *mut *mut c_void) -> Result<()> {
        if ppv.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *ppv = std::ptr::null_mut() };
        if outer.as_ref().is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let a: IMFActivate = activator::Activator::new()?.into();
        unsafe { a.query(riid, ppv).ok() }
    }
    fn LockServer(&self, _lock: BOOL) -> Result<()> {
        Ok(())
    }
}

#[no_mangle]
unsafe extern "system" fn DllGetClassObject(rclsid: *const GUID, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    if rclsid.is_null() || riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    unsafe {
        *ppv = std::ptr::null_mut();
        if *rclsid != CLSID_VCAM {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        log("DllGetClassObject");
        let f: IClassFactory = ClassFactory.into();
        f.query(riid, ppv)
    }
}

#[no_mangle]
extern "system" fn DllCanUnloadNow() -> HRESULT {
    // Frame Server тримає DLL завантаженою; безпечніше ніколи не дозволяти вивантаження.
    S_FALSE
}

fn module_path() -> Vec<u16> {
    let mut buf = vec![0u16; 1024];
    let h = HMODULE(MODULE.load(Ordering::SeqCst));
    let n = unsafe { GetModuleFileNameW(Some(h), &mut buf) } as usize;
    buf.truncate(n);
    buf.push(0);
    buf
}

fn set_sz(key: HKEY, name: PCWSTR, value: &[u16]) -> Result<()> {
    let bytes = unsafe { std::slice::from_raw_parts(value.as_ptr() as *const u8, value.len() * 2) };
    unsafe { RegSetValueExW(key, name, None, REG_SZ, Some(bytes)).ok() }
}

#[no_mangle]
extern "system" fn DllRegisterServer() -> HRESULT {
    let r = (|| -> Result<()> {
        let mut key = HKEY::default();
        unsafe {
            RegCreateKeyExW(HKEY_LOCAL_MACHINE, INPROC_KEY, None, PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_WRITE, None, &mut key, None).ok()?;
        }
        let path = module_path();
        let both: Vec<u16> = "Both\0".encode_utf16().collect();
        let res = set_sz(key, PCWSTR::null(), &path).and_then(|_| set_sz(key, w!("ThreadingModel"), &both));
        unsafe {
            let _ = RegCloseKey(key);
        }
        res
    })();
    match r {
        Ok(()) => S_OK,
        Err(e) => e.code(),
    }
}

#[no_mangle]
extern "system" fn DllUnregisterServer() -> HRESULT {
    unsafe {
        match RegDeleteTreeW(HKEY_LOCAL_MACHINE, CLSID_KEY).ok() {
            Ok(()) => S_OK,
            Err(e) => e.code(),
        }
    }
}

/// Чи зареєстрована DLL в системі (перевірка для програми).
pub fn is_registered() -> bool {
    let mut key = HKEY::default();
    let ok = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, INPROC_KEY, None, KEY_READ, &mut key).is_ok() };
    if ok {
        unsafe {
            let _ = RegCloseKey(key);
        }
    }
    ok
}

pub mod host {
    //! Сторона програми: створення віртуальної камери і передача кадрів.

    use windows::core::{Result, HSTRING};
    use windows::Win32::Media::MediaFoundation::*;

    /// Живе, поки існує об'єкт: камера видна в системі.
    pub struct VirtualCamera {
        cam: IMFVirtualCamera,
    }

    // IMFVirtualCamera — вільнопотоковий об'єкт.
    unsafe impl Send for VirtualCamera {}

    impl VirtualCamera {
        /// Потребує ініціалізованого COM (MTA) і MFStartup у поточному потоці.
        pub fn start() -> Result<Self> {
            unsafe {
                let cam = MFCreateVirtualCamera(
                    MFVirtualCameraType_SoftwareCameraSource,
                    MFVirtualCameraLifetime_Session,
                    MFVirtualCameraAccess_CurrentUser,
                    &HSTRING::from(super::CAMERA_NAME),
                    &HSTRING::from(super::CLSID_VCAM_STR),
                    None,
                )?;
                cam.Start(None)?;
                Ok(Self { cam })
            }
        }
    }

    impl Drop for VirtualCamera {
        fn drop(&mut self) {
            unsafe {
                let _ = self.cam.Stop();
                let _ = self.cam.Remove();
                let _ = self.cam.Shutdown();
            }
        }
    }
}
