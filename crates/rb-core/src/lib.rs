//! Конфіг, спільні типи кадрів/буферів, кільцеві буфери, метрики.

use std::sync::atomic::{AtomicU32, Ordering};

/// f32, який можна безпечно читати/писати з різних потоків без блокувань.
/// Використовується для параметрів, які UI змінює «на льоту», та для метрів рівня.
#[derive(Debug, Default)]
pub struct AtomicF32(AtomicU32);

impl AtomicF32 {
    pub const fn new_bits(bits: u32) -> Self {
        Self(AtomicU32::new(bits))
    }
    pub fn new(v: f32) -> Self {
        Self(AtomicU32::new(v.to_bits()))
    }
    #[inline]
    pub fn load(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
    #[inline]
    pub fn store(&self, v: f32) {
        self.0.store(v.to_bits(), Ordering::Relaxed)
    }
}

/// Відеокадр у форматі BGRA (8 біт на канал), рядки зверху вниз, без відступів.
#[derive(Clone, Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    /// Час захоплення від камери, одиниці 100 нс.
    pub timestamp_hns: i64,
    /// Момент, коли кадр отримано в програмі (для вимірювання затримки).
    pub captured_at: std::time::Instant,
    pub seq: u64,
}

/// Слот «останнього кадру»: виробник перезаписує, споживачі беруть найсвіжіший.
/// Старі кадри відкидаються — для живого відео затримка важливіша за кожен кадр.
#[derive(Default)]
pub struct FrameSlot {
    inner: std::sync::Mutex<Option<std::sync::Arc<Frame>>>,
    cv: std::sync::Condvar,
    /// Лічильник публікацій слоту — не залежить від `Frame::seq`, тож споживачі
    /// не «зависають», коли джерело перезапускається і нумерація кадрів починається знову.
    generation: std::sync::atomic::AtomicU64,
}

impl FrameSlot {
    pub fn publish(&self, f: Frame) {
        self.publish_arc(std::sync::Arc::new(f));
    }

    /// Публікує вже спільний кадр без копіювання пікселів.
    pub fn publish_arc(&self, f: std::sync::Arc<Frame>) {
        *self.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
        self.generation.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.cv.notify_all();
    }

    pub fn latest(&self) -> Option<std::sync::Arc<Frame>> {
        self.inner.lock().unwrap().clone()
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Чекає наступну публікацію після `last_gen` (оновлює його). Стійко до перезапусків джерела.
    pub fn wait_next(
        &self,
        last_gen: &mut u64,
        timeout: std::time::Duration,
    ) -> Option<std::sync::Arc<Frame>> {
        let g = self.inner.lock().unwrap();
        let (g, _) = self
            .cv
            .wait_timeout_while(g, timeout, |_| self.generation() <= *last_gen)
            .unwrap();
        let gen = self.generation();
        if gen > *last_gen {
            *last_gen = gen;
            g.clone()
        } else {
            None
        }
    }

    /// Чекає кадр новіший за `after_seq` (або таймаут).
    pub fn wait_newer(
        &self,
        after_seq: u64,
        timeout: std::time::Duration,
    ) -> Option<std::sync::Arc<Frame>> {
        let g = self.inner.lock().unwrap();
        let (g, _) = self
            .cv
            .wait_timeout_while(g, timeout, |f| f.as_ref().is_none_or(|f| f.seq <= after_seq))
            .unwrap();
        g.clone().filter(|f| f.seq > after_seq)
    }
}

/// Перетворення децибел у лінійний коефіцієнт.
#[inline]
pub fn db_to_lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Перетворення лінійного рівня в децибели (з нижньою межею -120 dB).
#[inline]
pub fn lin_to_db(lin: f32) -> f32 {
    20.0 * lin.max(1e-6).log10()
}
