//! IMFMediaSource віртуальної камери: один відеопотік NV12 1920x1080 @ 30 fps.

use std::sync::Mutex;

use windows::core::{implement, Interface, IUnknown, Ref, Result, GUID};
use windows::Win32::Foundation::{ERROR_SET_NOT_FOUND, E_POINTER, S_OK};
use windows::Win32::Media::KernelStreaming::{IKsControl, IKsControl_Impl, KSIDENTIFIER, PINNAME_VIDEO_CAPTURE};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows_core::ComObject;

use crate::shm::{FPS, FRAME_BYTES, HEIGHT, WIDTH};
use crate::stream::MediaStream;

struct State {
    queue: IMFMediaEventQueue,
    attrs: IMFAttributes,
    pd: IMFPresentationDescriptor,
    stream: Option<ComObject<MediaStream>>,
    started: bool,
    shutdown: bool,
}

#[implement(IMFMediaSourceEx, IMFGetService, IKsControl)]
pub struct MediaSource {
    st: Mutex<State>,
}

fn err_ptr() -> windows::core::Error {
    E_POINTER.into()
}

/// Медіатип, який ми віддаємо: NV12, BT.601 limited range, 1080p30.
pub fn make_media_type() -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, ((WIDTH as u64) << 32) | HEIGHT as u64)?;
        t.SetUINT64(&MF_MT_FRAME_RATE, ((FPS as u64) << 32) | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        t.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
        t.SetUINT32(&MF_MT_SAMPLE_SIZE, FRAME_BYTES as u32)?;
        t.SetUINT32(&MF_MT_DEFAULT_STRIDE, WIDTH)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT601.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(t)
    }
}

/// Атрибути потоку, за якими Frame Server розуміє, що це звичайний кольоровий відеопотік камери.
fn make_stream_attrs() -> Result<IMFAttributes> {
    unsafe {
        let mut a = None;
        MFCreateAttributes(&mut a, 4)?;
        let a = a.ok_or_else(err_ptr)?;
        a.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE)?;
        a.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, 0)?;
        a.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
        a.SetUINT32(&MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, MFFrameSourceTypes_Color.0 as u32)?;
        Ok(a)
    }
}

impl MediaSource {
    pub fn create(activator_attrs: &IMFAttributes) -> Result<IMFMediaSource> {
        unsafe {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 4)?;
            let attrs = attrs.ok_or_else(err_ptr)?;
            let _ = activator_attrs.CopyAllItems(&attrs);

            let queue = MFCreateEventQueue()?;
            let mt = make_media_type()?;
            let sd = MFCreateStreamDescriptor(0, &[Some(mt.clone())])?;
            sd.GetMediaTypeHandler()?.SetCurrentMediaType(&mt)?;
            let stream_attrs = make_stream_attrs()?;
            stream_attrs.CopyAllItems(&sd.cast::<IMFAttributes>()?)?;
            let pd = MFCreatePresentationDescriptor(Some(&[Some(sd.clone())]))?;
            pd.SelectStream(0)?;

            let obj = ComObject::new(MediaSource {
                st: Mutex::new(State { queue, attrs, pd, stream: None, started: false, shutdown: false }),
            });
            let ex: IMFMediaSourceEx = obj.to_interface();
            let src: IMFMediaSource = ex.cast()?;
            let stream = ComObject::new(MediaStream::new(src.clone(), sd, stream_attrs)?);
            obj.st.lock().unwrap_or_else(|e| e.into_inner()).stream = Some(stream);
            crate::log("MediaSource створено");
            Ok(src)
        }
    }

    fn queue(&self) -> Result<IMFMediaEventQueue> {
        let st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        if st.shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }
        Ok(st.queue.clone())
    }
}

impl IMFMediaEventGenerator_Impl for MediaSource_Impl {
    fn GetEvent(&self, flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        // Не тримаємо м'ютекс під час блокуючого очікування.
        let q = self.queue()?;
        unsafe { q.GetEvent(flags.0) }
    }
    fn BeginGetEvent(&self, cb: Ref<IMFAsyncCallback>, state: Ref<IUnknown>) -> Result<()> {
        let q = self.queue()?;
        let cb = cb.as_ref().ok_or_else(err_ptr)?;
        unsafe { q.BeginGetEvent(cb, state.as_ref()) }
    }
    fn EndGetEvent(&self, result: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
        let q = self.queue()?;
        let r = result.as_ref().ok_or_else(err_ptr)?;
        unsafe { q.EndGetEvent(r) }
    }
    fn QueueEvent(&self, met: u32, ext: *const GUID, hr: windows::core::HRESULT, v: *const PROPVARIANT) -> Result<()> {
        let q = self.queue()?;
        unsafe { q.QueueEventParamVar(met, ext, hr, v) }
    }
}

impl IMFMediaSource_Impl for MediaSource_Impl {
    fn GetCharacteristics(&self) -> Result<u32> {
        let _ = self.queue()?;
        Ok(MFMEDIASOURCE_IS_LIVE.0 as u32)
    }

    fn CreatePresentationDescriptor(&self) -> Result<IMFPresentationDescriptor> {
        let st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        if st.shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }
        unsafe { st.pd.Clone() }
    }

    fn Start(&self, pd: Ref<IMFPresentationDescriptor>, _fmt: *const GUID, pos: *const PROPVARIANT) -> Result<()> {
        if pd.as_ref().is_none() {
            return Err(E_POINTER.into());
        }
        let (queue, stream, was_started) = {
            let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
            if st.shutdown {
                return Err(MF_E_SHUTDOWN.into());
            }
            let s = st.stream.clone().ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))?;
            let was = st.started;
            st.started = true;
            (st.queue.clone(), s, was)
        };
        let empty = PROPVARIANT::default();
        let pos = if pos.is_null() { &empty as *const _ } else { pos };
        unsafe {
            let unk: IUnknown = stream.to_interface();
            let met = if was_started { MEUpdatedStream } else { MENewStream };
            queue.QueueEventParamUnk(met.0 as u32, &GUID::zeroed(), S_OK, &unk)?;
            stream.start(pos)?;
            queue.QueueEventParamVar(MESourceStarted.0 as u32, &GUID::zeroed(), S_OK, pos)?;
        }
        crate::log("Start");
        Ok(())
    }

    fn Stop(&self) -> Result<()> {
        let (queue, stream) = {
            let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
            if st.shutdown {
                return Err(MF_E_SHUTDOWN.into());
            }
            st.started = false;
            (st.queue.clone(), st.stream.clone())
        };
        if let Some(s) = stream {
            s.stop()?;
        }
        let empty = PROPVARIANT::default();
        unsafe { queue.QueueEventParamVar(MESourceStopped.0 as u32, &GUID::zeroed(), S_OK, &empty)? };
        crate::log("Stop");
        Ok(())
    }

    fn Pause(&self) -> Result<()> {
        // Живе джерело не підтримує паузу.
        Err(MF_E_INVALID_STATE_TRANSITION.into())
    }

    fn Shutdown(&self) -> Result<()> {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        if st.shutdown {
            return Ok(());
        }
        st.shutdown = true;
        unsafe {
            let _ = st.queue.Shutdown();
        }
        // Розриваємо циклічне посилання source <-> stream.
        if let Some(s) = st.stream.take() {
            s.shutdown();
        }
        crate::log("Shutdown");
        Ok(())
    }
}

impl IMFMediaSourceEx_Impl for MediaSource_Impl {
    fn GetSourceAttributes(&self) -> Result<IMFAttributes> {
        let st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        if st.shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }
        Ok(st.attrs.clone())
    }
    fn GetStreamAttributes(&self, id: u32) -> Result<IMFAttributes> {
        let st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        if st.shutdown {
            return Err(MF_E_SHUTDOWN.into());
        }
        if id != 0 {
            return Err(MF_E_INVALIDSTREAMNUMBER.into());
        }
        st.stream.as_ref().map(|s| s.attrs()).ok_or_else(|| MF_E_SHUTDOWN.into())
    }
    fn SetD3DManager(&self, _m: Ref<IUnknown>) -> Result<()> {
        // Кадри віддаємо в системній пам'яті — D3D-менеджер не потрібен.
        Ok(())
    }
}

impl IMFGetService_Impl for MediaSource_Impl {
    fn GetService(&self, _s: *const GUID, _r: *const GUID, _p: *mut *mut core::ffi::c_void) -> Result<()> {
        Err(MF_E_UNSUPPORTED_SERVICE.into())
    }
}

/// Керування властивостями камери (яскравість тощо) не підтримуємо.
impl IKsControl_Impl for MediaSource_Impl {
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
