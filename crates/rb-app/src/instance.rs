//! Одна копія програми на користувача. Повторний запуск (ярлик, коли програма вже в треї
//! після автозапуску) не відкриває другу копію — вона б змагалася за камеру й мікрофон, —
//! а просить уже запущену показати своє вікно.

use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE,
};

/// Тримає м'ютекс єдиного екземпляра, поки живе.
pub struct Instance {
    mutex: HANDLE,
    show_event: HANDLE,
}

// Дескриптори ядра Windows можна використовувати з будь-якого потоку.
unsafe impl Send for Instance {}
unsafe impl Sync for Instance {}

/// `None` — програма вже запущена (їй надіслано запит показати вікно).
pub fn acquire() -> Option<Instance> {
    unsafe {
        let mutex = CreateMutexW(None, false, w!("Local\\rbroadcast_single_instance")).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(mutex);
            if let Ok(ev) = OpenEventW(EVENT_MODIFY_STATE, false, w!("Local\\rbroadcast_show")) {
                let _ = SetEvent(ev);
                let _ = CloseHandle(ev);
            }
            return None;
        }
        let show_event = CreateEventW(None, false, false, w!("Local\\rbroadcast_show")).unwrap_or_default();
        Some(Instance { mutex, show_event })
    }
}

impl Instance {
    /// Фоновий потік: щоразу, коли інша копія просить показатись, викликає `on_show`.
    pub fn on_show(&self, on_show: impl Fn() + Send + 'static) {
        if self.show_event.is_invalid() {
            return;
        }
        let ev = self.show_event.0 as usize;
        let _ = std::thread::Builder::new().name("rb-instance".into()).spawn(move || loop {
            if unsafe { WaitForSingleObject(HANDLE(ev as *mut _), INFINITE) }.0 != 0 {
                return;
            }
            on_show();
        });
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.mutex);
            // show_event не закриваємо: його чекає фоновий потік до завершення процесу.
        }
    }
}
