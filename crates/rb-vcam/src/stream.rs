//! IMFMediaStream: на кожен RequestSample віддає найсвіжіший кадр зі спільної пам'яті.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{implement, Interface, IUnknown, Ref, Result, GUID};
use windows::Win32::Foundation::{ERROR_SET_NOT_FOUND, E_POINTER, S_OK};
use windows::Win32::Media::KernelStreaming::{IKsControl, IKsControl_Impl, KSIDENTIFIER};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;

use crate::shm::{Shared, FPS, FRAME_BYTES, HEIGHT, WIDTH};

struct State {
    source: Option<IMFMediaSource>,
    running: bool,
    shutdown: bool,
    stream_state: MF_STREAM_STATE,
    last_sample: Option<Instant>,
    shm: Option<Shared>,
    shm_retry: Option<Instant>,
    frames: u64,
}

#[implement(IMFMediaStream2, IKsControl)]
pub struct MediaStream {
    queue: IMFMediaEventQueue,
    sd: IMFStreamDescriptor,
    attrs: IMFAttributes,
    st: Mutex<State>,
}

impl MediaStream {
    pub fn new(source: IMFMediaSource, sd: IMFStreamDescriptor, attrs: IMFAttributes) -> Result<Self> {
        let queue = unsafe { MFCreateEventQueue()? };
        Ok(Self {
            queue,
            sd,
            attrs,
            st: Mutex::new(State {
                source: Some(source),
                running: false,
                shutdown: false,
                stream_state: MF_STREAM_STATE_STOPPED,
                last_sample: None,
                shm: None,
                shm_retry: None,
                frames: 0,
            }),
        })
    }

    pub fn attrs(&self) -> IMFAttributes {
        self.attrs.clone()
    }

    pub fn start(&self, pos: *const PROPVARIANT) -> Result<()> {
        {
            let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
            st.running = true;
            st.stream_state = MF_STREAM_STATE_RUNNING;
        }
        unsafe { self.queue.QueueEventParamVar(MEStreamStarted.0 as u32, &GUID::zeroed(), S_OK, pos) }
    }

    pub fn stop(&self) -> Result<()> {
        {
            let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
            st.running = false;
            st.stream_state = MF_STREAM_STATE_STOPPED;
        }
        let empty = PROPVARIANT::default();
        unsafe { self.queue.QueueEventParamVar(MEStreamStopped.0 as u32, &GUID::zeroed(), S_OK, &empty) }
    }

    pub fn shutdown(&self) {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        st.shutdown = true;
        st.running = false;
        st.source = None;
        st.shm = None;
        unsafe {
            let _ = self.queue.Shutdown();
        }
    }

    fn check(&self) -> Result<()> {
        if self.st.lock().unwrap_or_else(|e| e.into_inner()).shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }
        Ok(())
    }

    /// Заповнює буфер кадром: зі спільної пам'яті, або заставкою «немає сигналу».
    fn fill(&self, dst: &mut [u8]) {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        if st.shm.is_none() && st.shm_retry.map_or(true, |t| t.elapsed() > Duration::from_secs(1)) {
            st.shm_retry = Some(Instant::now());
            match Shared::create() {
                Ok(s) => {
                    crate::log("спільну пам'ять створено");
                    st.shm = Some(s);
                }
                Err(e) => crate::log(&format!("спільна пам'ять: {e}")),
            }
        }
        let ok = st.shm.as_ref().map_or(false, |s| s.read(dst, 1000));
        if !ok {
            placeholder(dst, st.frames);
        }
        st.frames += 1;
    }
}

/// Заставка: темно-сірий кадр з повільно рухомою світлою смугою — видно, що камера жива,
/// але rbroadcast не запущено.
fn placeholder(dst: &mut [u8], frame: u64) {
    let (w, h) = (WIDTH as usize, HEIGHT as usize);
    let (y, uv) = dst.split_at_mut(w * h);
    y.fill(32);
    uv.fill(128);
    let bar = (frame as usize * 8) % w;
    for row in h / 2 - 4..h / 2 + 4 {
        let s = row * w;
        for x in bar..(bar + 160).min(w) {
            y[s + x] = 90;
        }
    }
}

impl IMFMediaEventGenerator_Impl for MediaStream_Impl {
    fn GetEvent(&self, flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        self.check()?;
        unsafe { self.queue.GetEvent(flags.0) }
    }
    fn BeginGetEvent(&self, cb: Ref<IMFAsyncCallback>, state: Ref<IUnknown>) -> Result<()> {
        self.check()?;
        let cb = cb.as_ref().ok_or_else(|| windows::core::Error::from(E_POINTER))?;
        unsafe { self.queue.BeginGetEvent(cb, state.as_ref()) }
    }
    fn EndGetEvent(&self, result: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
        self.check()?;
        let r = result.as_ref().ok_or_else(|| windows::core::Error::from(E_POINTER))?;
        unsafe { self.queue.EndGetEvent(r) }
    }
    fn QueueEvent(&self, met: u32, ext: *const GUID, hr: windows::core::HRESULT, v: *const PROPVARIANT) -> Result<()> {
        self.check()?;
        unsafe { self.queue.QueueEventParamVar(met, ext, hr, v) }
    }
}

impl IMFMediaStream_Impl for MediaStream_Impl {
    fn GetMediaSource(&self) -> Result<IMFMediaSource> {
        let st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        st.source.clone().ok_or_else(|| MF_E_SHUTDOWN.into())
    }

    fn GetStreamDescriptor(&self) -> Result<IMFStreamDescriptor> {
        self.check()?;
        Ok(self.sd.clone())
    }

    fn RequestSample(&self, token: Ref<IUnknown>) -> Result<()> {
        // Темп 30 fps: якщо кадр просять раніше — трохи чекаємо (живе джерело).
        let wait = {
            let st = self.st.lock().unwrap_or_else(|e| e.into_inner());
            if st.shutdown {
                return Err(MF_E_SHUTDOWN.into());
            }
            if !st.running {
                return Err(MF_E_MEDIA_SOURCE_WRONGSTATE.into());
            }
            let period = Duration::from_micros(1_000_000 / FPS as u64);
            st.last_sample.and_then(|t| period.checked_sub(t.elapsed()))
        };
        if let Some(d) = wait {
            std::thread::sleep(d);
        }

        unsafe {
            let buf = MFCreateMemoryBuffer(FRAME_BYTES as u32)?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)?;
            let dst = std::slice::from_raw_parts_mut(ptr, FRAME_BYTES);
            self.fill(dst);
            buf.Unlock()?;
            buf.SetCurrentLength(FRAME_BYTES as u32)?;

            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(MFGetSystemTime())?;
            sample.SetSampleDuration(10_000_000 / FPS as i64)?;
            sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
            if let Some(t) = token.as_ref() {
                sample.SetUnknown(&MFSampleExtension_Token, t)?;
            }
            self.st.lock().unwrap_or_else(|e| e.into_inner()).last_sample = Some(Instant::now());
            let unk: IUnknown = sample.cast()?;
            self.queue.QueueEventParamUnk(MEMediaSample.0 as u32, &GUID::zeroed(), S_OK, &unk)
        }
    }
}

impl IMFMediaStream2_Impl for MediaStream_Impl {
    fn SetStreamState(&self, value: MF_STREAM_STATE) -> Result<()> {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        st.stream_state = value;
        st.running = value == MF_STREAM_STATE_RUNNING;
        Ok(())
    }
    fn GetStreamState(&self) -> Result<MF_STREAM_STATE> {
        Ok(self.st.lock().unwrap_or_else(|e| e.into_inner()).stream_state)
    }
}

impl IKsControl_Impl for MediaStream_Impl {
    fn KsProperty(&self, _p: *const KSIDENTIFIER, _pl: u32, _d: *mut core::ffi::c_void, _dl: u32, _r: *mut u32) -> Result<()> {
        Err(ERROR_SET_NOT_FOUND.to_hresult().into())
    }
    fn KsMethod(&self, _p: *const KSIDENTIFIER, _pl: u32, _d: *mut core::ffi::c_void, _dl: u32, _r: *mut u32) -> Result<()> {
        Err(ERROR_SET_NOT_FOUND.to_hresult().into())
    }
    fn KsEvent(&self, _p: *const KSIDENTIFIER, _pl: u32, _d: *mut core::ffi::c_void, _dl: u32, _r: *mut u32) -> Result<()> {
        Err(ERROR_SET_NOT_FOUND.to_hresult().into())
    }
}
