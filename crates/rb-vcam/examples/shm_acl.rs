//! Тест дозволів спільної пам'яті vcam (не чіпає справжню камеру — окремі назви об'єктів).
//!   shm_acl create            — створює два об'єкти: зі старим SDDL (Everyone+Low) і з новим, тримає 120 с
//!   shm_acl probe <out.txt>   — пробує відкрити обидва на читання/запис, пише результат у файл
use rb_vcam::shm::{self, Shared};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{LocalFree, HLOCAL, INVALID_HANDLE_VALUE};
use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Memory::{CreateFileMappingW, OpenFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, PAGE_READWRITE};

const NEW: PCWSTR = w!("Global\\rb_acl_test_new");
const OLD: PCWSTR = w!("Global\\rb_acl_test_old");
const OLD_SDDL: PCWSTR = w!("D:(A;;GA;;;WD)(A;;GA;;;SY)(A;;GA;;;LS)(A;;GA;;;BA)S:(ML;;NW;;;LW)");

fn try_open(name: PCWSTR, access: u32) -> String {
    match unsafe { OpenFileMappingW(access, false, name) } {
        Ok(_) => "OK".into(),
        Err(e) => format!("DENIED({:#x})", e.code().0),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("create") => {
            let _new = Shared::create_named(NEW).expect("create new");
            unsafe {
                let mut psd = PSECURITY_DESCRIPTOR::default();
                ConvertStringSecurityDescriptorToSecurityDescriptorW(OLD_SDDL, SDDL_REVISION_1, &mut psd, None).unwrap();
                let sa = SECURITY_ATTRIBUTES { nLength: 24, lpSecurityDescriptor: psd.0, bInheritHandle: false.into() };
                let _old = CreateFileMappingW(INVALID_HANDLE_VALUE, Some(&sa), PAGE_READWRITE, 0, 4096, OLD).expect("create old");
                let _ = LocalFree(Some(HLOCAL(psd.0)));
                println!("created; holding 120 s");
                std::thread::sleep(std::time::Duration::from_secs(120));
            }
        }
        Some("probe") => {
            let out = args.get(2).expect("out file");
            let frame = vec![0x80u8; shm::FRAME_BYTES];
            let app = match Shared::open_named(NEW) {
                Ok(s) => {
                    s.write(&frame);
                    "OK (open_named + write)".to_string()
                }
                Err(e) => format!("DENIED({:#x})", e.code().0),
            };
            let r = format!(
                "new: app_open_write={app} read={} write={}\nold: read={} write={}\n",
                try_open(NEW, FILE_MAP_READ.0),
                try_open(NEW, FILE_MAP_WRITE.0),
                try_open(OLD, FILE_MAP_READ.0),
                try_open(OLD, FILE_MAP_WRITE.0)
            );
            std::fs::write(out, r).unwrap();
        }
        _ => eprintln!("usage: shm_acl create | probe <out>"),
    }
}
