//! Event-driven Linux WebKitGTK frame pipeline: `GtkOffscreenWindow`
//! `damage-event` -> 3-slot `libgbm` linear `ARGB8888` `dmabuf` ring (with
//! automatic `memfd_create` `shmRing` fallback when GBM/Vulkan dmabuf import
//! is unavailable). Zero polling timers; 0% CPU when idle.
use crate::ipc::IpcSender;
use gtk::prelude::*;
use gtk::{cairo, gdk, glib};
use serde_json::json;
use std::{
    cell::{Cell, RefCell},
    ffi::{CString, c_void},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    rc::Rc,
};
use webkit2gtk::WebViewExt;

const RING_SLOTS: usize = 3;
const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
const GBM_BO_USE_LINEAR: u32 = 1 << 4;
const GBM_BO_TRANSFER_WRITE: u32 = 1 << 1;

type FnCreateDevice = unsafe extern "C" fn(libc::c_int) -> *mut c_void;
type FnDeviceDestroy = unsafe extern "C" fn(*mut c_void);
type FnBoCreate = unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32) -> *mut c_void;
type FnBoMap = unsafe extern "C" fn(
    *mut c_void,
    u32,
    u32,
    u32,
    u32,
    u32,
    *mut u32,
    *mut *mut c_void,
) -> *mut c_void;
type FnBoUnmap = unsafe extern "C" fn(*mut c_void, *mut c_void);
type FnBoGetFd = unsafe extern "C" fn(*mut c_void) -> libc::c_int;
type FnBoGetStride = unsafe extern "C" fn(*mut c_void) -> u32;
type FnBoDestroy = unsafe extern "C" fn(*mut c_void);

struct GbmLib {
    handle: *mut c_void,
    create_device: FnCreateDevice,
    device_destroy: FnDeviceDestroy,
    bo_create: FnBoCreate,
    bo_map: FnBoMap,
    bo_unmap: FnBoUnmap,
    bo_get_fd: FnBoGetFd,
    bo_get_stride: FnBoGetStride,
    bo_destroy: FnBoDestroy,
}

impl Drop for GbmLib {
    fn drop(&mut self) {
        unsafe {
            libc::dlclose(self.handle);
        }
    }
}

impl GbmLib {
    fn load() -> Option<Rc<Self>> {
        unsafe {
            let handle = libc::dlopen(c"libgbm.so.1".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if handle.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let Ok(cname) = CString::new($name) else {
                        libc::dlclose(handle);
                        return None;
                    };
                    let ptr = libc::dlsym(handle, cname.as_ptr());
                    if ptr.is_null() {
                        libc::dlclose(handle);
                        return None;
                    }
                    std::mem::transmute::<*mut c_void, $ty>(ptr)
                }};
            }
            Some(Rc::new(Self {
                handle,
                create_device: sym!("gbm_create_device", FnCreateDevice),
                device_destroy: sym!("gbm_device_destroy", FnDeviceDestroy),
                bo_create: sym!("gbm_bo_create", FnBoCreate),
                bo_map: sym!("gbm_bo_map", FnBoMap),
                bo_unmap: sym!("gbm_bo_unmap", FnBoUnmap),
                bo_get_fd: sym!("gbm_bo_get_fd", FnBoGetFd),
                bo_get_stride: sym!("gbm_bo_get_stride", FnBoGetStride),
                bo_destroy: sym!("gbm_bo_destroy", FnBoDestroy),
            }))
        }
    }
}

struct GbmDevice {
    lib: Rc<GbmLib>,
    dev: *mut c_void,
    _fd: OwnedFd,
}

impl Drop for GbmDevice {
    fn drop(&mut self) {
        unsafe {
            (self.lib.device_destroy)(self.dev);
        }
    }
}

impl GbmDevice {
    fn open(render_node: &str) -> Option<Rc<Self>> {
        let lib = GbmLib::load()?;
        let c_path = CString::new(render_node).ok()?;
        let raw_fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if raw_fd < 0 {
            return None;
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let dev = unsafe { (lib.create_device)(fd.as_raw_fd()) };
        if dev.is_null() {
            return None;
        }
        Some(Rc::new(Self { lib, dev, _fd: fd }))
    }
}

struct DmabufSlot {
    gbm: Rc<GbmDevice>,
    bo: *mut c_void,
    stride: u32,
    width: u32,
    height: u32,
}

impl Drop for DmabufSlot {
    fn drop(&mut self) {
        unsafe {
            (self.gbm.lib.bo_destroy)(self.bo);
        }
    }
}

impl DmabufSlot {
    fn allocate(gbm: &Rc<GbmDevice>, width: u32, height: u32) -> Option<(Self, OwnedFd)> {
        let bo = unsafe {
            (gbm.lib.bo_create)(
                gbm.dev,
                width,
                height,
                DRM_FORMAT_ARGB8888,
                GBM_BO_USE_LINEAR,
            )
        };
        if bo.is_null() {
            return None;
        }
        let slot = Self {
            gbm: Rc::clone(gbm),
            bo,
            stride: unsafe { (gbm.lib.bo_get_stride)(bo) },
            width,
            height,
        };
        if u64::from(slot.stride) < u64::from(width) * 4 {
            return None;
        }
        let raw_fd = unsafe { (gbm.lib.bo_get_fd)(bo) };
        if raw_fd < 0 {
            return None;
        }
        unsafe {
            let flags = libc::fcntl(raw_fd, libc::F_GETFD);
            if flags >= 0 {
                let _ = libc::fcntl(raw_fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let len = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
        unsafe {
            libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_SET);
        }
        let needed = u64::from(slot.stride) * u64::from(height);
        if len < 0 || (len as u64) < needed {
            return None;
        }
        Some((slot, fd))
    }

    fn probe_map(&self) -> bool {
        let mut map_stride = 0u32;
        let mut map_data = std::ptr::null_mut();
        let ptr = unsafe {
            (self.gbm.lib.bo_map)(
                self.bo,
                0,
                0,
                self.width,
                self.height,
                GBM_BO_TRANSFER_WRITE,
                &raw mut map_stride,
                &raw mut map_data,
            )
        };
        if ptr.is_null() {
            return false;
        }
        let ok = u64::from(map_stride) >= u64::from(self.width) * 4;
        unsafe {
            (self.gbm.lib.bo_unmap)(self.bo, map_data);
        }
        ok
    }

    fn paint_webview(&self, web: &webkit2gtk::WebView, native_scale: i32) -> bool {
        let mut map_stride = 0u32;
        let mut map_data = std::ptr::null_mut();
        let ptr = unsafe {
            (self.gbm.lib.bo_map)(
                self.bo,
                0,
                0,
                self.width,
                self.height,
                GBM_BO_TRANSFER_WRITE,
                &raw mut map_stride,
                &raw mut map_data,
            )
        };
        if ptr.is_null() {
            return false;
        }
        let ok = paint_webview_to_bgra(
            web,
            native_scale,
            self.width,
            self.height,
            ptr.cast::<u8>(),
            map_stride as usize,
        );
        // Unmap flushes CPU writes to the linear BO on staged GBM drivers (NVIDIA).
        unsafe {
            (self.gbm.lib.bo_unmap)(self.bo, map_data);
        }
        ok
    }
}

struct ShmSlot {
    ptr: *mut u8,
    len: usize,
    width: u32,
    height: u32,
}

impl Drop for ShmSlot {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

impl ShmSlot {
    fn allocate(width: u32, height: u32) -> Option<(Self, OwnedFd)> {
        let len = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        if len == 0 {
            return None;
        }
        let fd = create_shm_fd()?;
        if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } != 0 {
            return None;
        }
        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return None;
        }
        Some((
            Self {
                ptr: mapped.cast::<u8>(),
                len,
                width,
                height,
            },
            fd,
        ))
    }

    fn paint_webview(&self, web: &webkit2gtk::WebView, native_scale: i32) -> bool {
        paint_webview_to_bgra(
            web,
            native_scale,
            self.width,
            self.height,
            self.ptr,
            self.width as usize * 4,
        )
    }
}

fn create_shm_fd() -> Option<OwnedFd> {
    let raw = unsafe { libc::memfd_create(c"muqun-webview-shm".as_ptr(), libc::MFD_CLOEXEC) };
    if raw >= 0 {
        return Some(unsafe { OwnedFd::from_raw_fd(raw) });
    }
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let name = CString::new(format!(
        "/muqun-wv-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
    .ok()?;
    let shm = unsafe {
        libc::shm_open(
            name.as_ptr(),
            libc::O_CREAT | libc::O_EXCL | libc::O_RDWR | libc::O_CLOEXEC,
            0o600,
        )
    };
    if shm < 0 {
        return None;
    }
    unsafe {
        let _ = libc::shm_unlink(name.as_ptr());
        Some(OwnedFd::from_raw_fd(shm))
    }
}

enum RingKind {
    Dmabuf([DmabufSlot; RING_SLOTS]),
    Shm([ShmSlot; RING_SLOTS]),
}

struct Ring {
    generation: u64,
    size: (u32, u32),
    in_flight: [bool; RING_SLOTS],
    next_slot: usize,
    kind: RingKind,
}

impl Ring {
    fn new_dmabuf(
        gbm: &Rc<GbmDevice>,
        ipc: &IpcSender,
        generation: u64,
        width: u32,
        height: u32,
    ) -> Option<Self> {
        let (s0, fd0) = DmabufSlot::allocate(gbm, width, height)?;
        if !s0.probe_map() {
            return None;
        }
        let (s1, fd1) = DmabufSlot::allocate(gbm, width, height)?;
        let (s2, fd2) = DmabufSlot::allocate(gbm, width, height)?;
        let strides = [s0.stride, s1.stride, s2.stride];
        ipc.send_json_with_fds(
            &json!({
                "type": "dmabufRing",
                "generation": generation,
                "width": width,
                "height": height,
                "strides": strides,
                "offsets": [0u32, 0, 0],
                "fourcc": DRM_FORMAT_ARGB8888,
                "modifier": 0u64,
            }),
            &[fd0.as_raw_fd(), fd1.as_raw_fd(), fd2.as_raw_fd()],
        )
        .ok()?;
        Some(Self {
            generation,
            size: (width, height),
            in_flight: [false; RING_SLOTS],
            next_slot: 0,
            kind: RingKind::Dmabuf([s0, s1, s2]),
        })
    }

    fn new_shm(ipc: &IpcSender, generation: u64, width: u32, height: u32) -> Option<Self> {
        let (s0, fd0) = ShmSlot::allocate(width, height)?;
        let (s1, fd1) = ShmSlot::allocate(width, height)?;
        let (s2, fd2) = ShmSlot::allocate(width, height)?;
        let byte_len = s0.len;
        ipc.send_json_with_fds(
            &json!({
                "type": "shmRing",
                "generation": generation,
                "width": width,
                "height": height,
                "stride": width * 4,
                "byteLen": byte_len,
            }),
            &[fd0.as_raw_fd(), fd1.as_raw_fd(), fd2.as_raw_fd()],
        )
        .ok()?;
        Some(Self {
            generation,
            size: (width, height),
            in_flight: [false; RING_SLOTS],
            next_slot: 0,
            kind: RingKind::Shm([s0, s1, s2]),
        })
    }

    fn claim_slot(&self) -> Option<usize> {
        (0..RING_SLOTS)
            .map(|i| (self.next_slot + i) % RING_SLOTS)
            .find(|&s| !self.in_flight[s])
    }
}

pub struct Frames {
    window: gtk::OffscreenWindow,
    web: webkit2gtk::WebView,
    ipc: IpcSender,
    gbm: RefCell<Option<Rc<GbmDevice>>>,
    ring: RefCell<Option<Ring>>,
    next_generation: Cell<u64>,
    next_frame_id: Cell<u64>,
    widget_size: Cell<(i32, i32)>,
    raster_size: Cell<(i32, i32)>,
    native_scale: Cell<i32>,
    visible: Cell<bool>,
    dirty_pending: Cell<bool>,
    idle_queued: Cell<bool>,
}

impl Frames {
    pub fn new(
        window: gtk::OffscreenWindow,
        web: &webkit2gtk::WebView,
        ipc: IpcSender,
        widget_size: (i32, i32),
        raster_size: (i32, i32),
        native_scale: i32,
        render_node: Option<&str>,
    ) -> Rc<Self> {
        let gbm = render_node.and_then(GbmDevice::open);
        let this = Rc::new(Self {
            window: window.clone(),
            web: web.clone(),
            ipc,
            gbm: RefCell::new(gbm),
            ring: RefCell::new(None),
            next_generation: Cell::new(0),
            next_frame_id: Cell::new(0),
            widget_size: Cell::new(widget_size),
            raster_size: Cell::new(raster_size),
            native_scale: Cell::new(native_scale.max(1)),
            visible: Cell::new(true),
            dirty_pending: Cell::new(false),
            idle_queued: Cell::new(false),
        });

        let on_damage = Rc::downgrade(&this);
        window.connect_damage_event(move |_, _| {
            if let Some(frames) = on_damage.upgrade() {
                frames.capture_now();
            }
            false
        });

        let on_load = Rc::downgrade(&this);
        web.connect_load_changed(move |_, _| {
            if let Some(frames) = on_load.upgrade() {
                frames.request_capture();
            }
        });

        this.request_capture();
        this
    }

    pub fn resize(
        self: &Rc<Self>,
        widget_size: (i32, i32),
        raster_size: (i32, i32),
        native_scale: i32,
    ) {
        let prev_w = self.widget_size.replace(widget_size);
        let prev_r = self.raster_size.replace(raster_size);
        let prev_s = self.native_scale.replace(native_scale.max(1));
        if (prev_w, prev_r, prev_s) != (widget_size, raster_size, native_scale.max(1)) {
            self.dirty_pending.set(false);
            self.request_capture();
        }
    }

    pub fn set_visible(self: &Rc<Self>, visible: bool) {
        self.visible.set(visible);
        if visible {
            self.request_capture();
        } else {
            self.dirty_pending.set(false);
        }
    }

    pub fn release_slot(&self, generation: u64, slot: usize) {
        let should_capture = {
            let mut borrow = self.ring.borrow_mut();
            let Some(ring) = borrow.as_mut() else {
                return;
            };
            if ring.generation != generation || slot >= RING_SLOTS {
                return;
            }
            ring.in_flight[slot] = false;
            self.dirty_pending.replace(false)
        };
        if should_capture {
            self.capture_now();
        }
    }

    pub fn fallback_shm(&self) {
        *self.gbm.borrow_mut() = None;
        *self.ring.borrow_mut() = None;
        self.dirty_pending.set(false);
        self.capture_now();
    }

    fn request_capture(self: &Rc<Self>) {
        if !self.visible.get() || self.idle_queued.replace(true) {
            return;
        }
        self.window.queue_draw();
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(this) = weak.upgrade() {
                this.idle_queued.set(false);
                this.capture_now();
            }
        });
    }

    fn next_gen(&self) -> u64 {
        let g = self.next_generation.get() + 1;
        self.next_generation.set(g);
        g
    }

    fn capture_now(&self) {
        if !self.visible.get() {
            return;
        }
        let (ww, wh) = self.widget_size.get();
        let (w, h) = self.raster_size.get();
        let native_scale = self.native_scale.get();
        if ww <= 0 || wh <= 0 || w <= 0 || h <= 0 {
            return;
        }
        if (self.web.allocated_width(), self.web.allocated_height()) != (ww, wh) {
            return;
        }
        let (width, height) = (w as u32, h as u32);

        let mut ring_ref = self.ring.borrow_mut();
        if ring_ref.as_ref().is_none_or(|r| r.size != (width, height)) {
            *ring_ref = None;
            let dmabuf_ring = {
                let gbm_opt = self.gbm.borrow().clone();
                gbm_opt.and_then(|gbm| {
                    Ring::new_dmabuf(&gbm, &self.ipc, self.next_gen(), width, height)
                })
            };
            if let Some(r) = dmabuf_ring {
                *ring_ref = Some(r);
            } else {
                *self.gbm.borrow_mut() = None;
                let Some(r) = Ring::new_shm(&self.ipc, self.next_gen(), width, height) else {
                    return;
                };
                *ring_ref = Some(r);
            }
        }

        let Some(ring) = ring_ref.as_mut() else {
            return;
        };
        let Some(slot) = ring.claim_slot() else {
            self.dirty_pending.set(true);
            return;
        };

        let wrote = match &ring.kind {
            RingKind::Dmabuf(slots) => slots[slot].paint_webview(&self.web, native_scale),
            RingKind::Shm(slots) => slots[slot].paint_webview(&self.web, native_scale),
        };
        if !wrote {
            if matches!(ring.kind, RingKind::Dmabuf(_)) {
                drop(ring_ref);
                self.fallback_shm();
            }
            return;
        }

        ring.in_flight[slot] = true;
        ring.next_slot = (slot + 1) % RING_SLOTS;
        let generation = ring.generation;
        drop(ring_ref);

        let frame_id = self.next_frame_id.get() + 1;
        self.next_frame_id.set(frame_id);
        let _ = self.ipc.send_json(&json!({
            "type": "frame",
            "generation": generation,
            "slot": slot,
            "frameId": frame_id,
        }));
    }
}

/// Paint `WebKitWebView`'s composited Retina backing store directly into the
/// destination BGRA8 (`DRM_FORMAT_ARGB8888`) slot buffer without going through
/// `GtkOffscreenWindow`'s 1x `ImageSurface` or a second full-frame CPU copy.
fn paint_webview_to_bgra(
    web: &webkit2gtk::WebView,
    native_scale: i32,
    width: u32,
    height: u32,
    dst_ptr: *mut u8,
    dst_stride: usize,
) -> bool {
    let row_bytes = width as usize * 4;
    if dst_ptr.is_null() || width == 0 || height == 0 || dst_stride < row_bytes {
        return false;
    }
    let scale = f64::from(native_scale.max(1));

    #[cfg(target_endian = "little")]
    if dst_stride.is_multiple_of(4)
        && let Ok(stride_i32) = i32::try_from(dst_stride)
        && let Ok(surface) = unsafe {
            cairo::ImageSurface::create_for_data_unsafe(
                dst_ptr,
                cairo::Format::ARgb32,
                width as i32,
                height as i32,
                stride_i32,
            )
        }
    {
        surface.set_device_scale(scale, scale);
        let ok = if let Ok(cr) = cairo::Context::new(&surface) {
            web.draw(&cr);
            true
        } else {
            false
        };
        surface.flush();
        surface.finish();
        return ok;
    }

    let Ok(staging) =
        cairo::ImageSurface::create(cairo::Format::ARgb32, width as i32, height as i32)
    else {
        return false;
    };
    staging.set_device_scale(scale, scale);
    let Ok(cr) = cairo::Context::new(&staging) else {
        return false;
    };
    web.draw(&cr);
    drop(cr);
    copy_cairo_to_bgra(&staging, width, height, dst_ptr, dst_stride)
}

fn copy_cairo_to_bgra(
    image: &cairo::ImageSurface,
    width: u32,
    height: u32,
    dst_ptr: *mut u8,
    dst_stride: usize,
) -> bool {
    let row_bytes = width as usize * 4;
    if (image.width(), image.height()) != (width as i32, height as i32) || dst_stride < row_bytes {
        return false;
    }
    let format = image.format();
    if matches!(format, cairo::Format::ARgb32 | cairo::Format::Rgb24) {
        let src_stride = image.stride() as usize;
        if src_stride < row_bytes {
            return false;
        }
        let mut copied = false;
        let _ = image.with_data(|bytes| {
            if bytes.len() < src_stride.saturating_mul(height as usize) {
                return;
            }
            for y in 0..height as usize {
                let src_row = &bytes[y * src_stride..y * src_stride + row_bytes];
                let dst_row = unsafe {
                    std::slice::from_raw_parts_mut(dst_ptr.add(y * dst_stride), row_bytes)
                };
                if format == cairo::Format::ARgb32 {
                    #[cfg(target_endian = "little")]
                    dst_row.copy_from_slice(src_row);
                    #[cfg(target_endian = "big")]
                    for (src_px, dst_px) in src_row
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(dst_row.as_chunks_mut::<4>().0)
                    {
                        let [a, r, g, b] = *src_px;
                        *dst_px = [b, g, r, a];
                    }
                } else {
                    for (src_px, dst_px) in src_row
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(dst_row.as_chunks_mut::<4>().0)
                    {
                        let [_, r, g, b] = u32::from_ne_bytes(*src_px).to_be_bytes();
                        *dst_px = [b, g, r, 255];
                    }
                }
            }
            copied = true;
        });
        return copied;
    }

    let Some(pix) = gdk::pixbuf_get_from_surface(image, 0, 0, width as i32, height as i32) else {
        return false;
    };
    let bytes = pix.read_pixel_bytes();
    let channels = pix.n_channels() as usize;
    let src_stride = pix.rowstride() as usize;
    for (y, row) in bytes.chunks(src_stride).take(height as usize).enumerate() {
        let dst_row =
            unsafe { std::slice::from_raw_parts_mut(dst_ptr.add(y * dst_stride), row_bytes) };
        if channels == 4 {
            for (rgba, bgra) in row[..row_bytes]
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst_row.as_chunks_mut::<4>().0)
            {
                let [r, g, b, a] = *rgba;
                *bgra = [b, g, r, a];
            }
        } else if channels == 3 {
            for (rgb, bgra) in row
                .as_chunks::<3>()
                .0
                .iter()
                .take(width as usize)
                .zip(dst_row.as_chunks_mut::<4>().0)
            {
                let [r, g, b] = *rgb;
                *bgra = [b, g, r, 255];
            }
        } else {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cairo_argb32_and_rgb24_rows_copy_to_bgra8_with_pitched_strides() {
        // ARgb32: 0xAARRGGBB -> little-endian [B, G, R, A].
        let pixels = [
            0xff123456_u32,
            0x80402010,
            0xdeadbeef,
            0xffabcdef,
            0x40102030,
            0xdeadbeef,
        ];
        let data: Vec<u8> = pixels.iter().flat_map(|px| px.to_ne_bytes()).collect();
        let img =
            cairo::ImageSurface::create_for_data(data, cairo::Format::ARgb32, 2, 2, 12).unwrap();
        let mut dst = vec![0xaa_u8; 32];
        assert!(copy_cairo_to_bgra(&img, 2, 2, dst.as_mut_ptr(), 16));
        assert_eq!(&dst[..8], &[0x56, 0x34, 0x12, 0xff, 0x10, 0x20, 0x40, 0x80]);
        assert_eq!(&dst[8..16], &[0xaa; 8]);
        assert_eq!(
            &dst[16..24],
            &[0xef, 0xcd, 0xab, 0xff, 0x30, 0x20, 0x10, 0x40]
        );

        // Rgb24: 0x00RRGGBB -> [B, G, R, 255].
        let rgb_pixels = [0x00112233_u32, 0x00445566];
        let rgb_data: Vec<u8> = rgb_pixels.iter().flat_map(|px| px.to_ne_bytes()).collect();
        let rgb_img =
            cairo::ImageSurface::create_for_data(rgb_data, cairo::Format::Rgb24, 2, 1, 8).unwrap();
        let mut rgb_dst = [0u8; 8];
        assert!(copy_cairo_to_bgra(&rgb_img, 2, 1, rgb_dst.as_mut_ptr(), 8));
        assert_eq!(rgb_dst, [0x33, 0x22, 0x11, 255, 0x66, 0x55, 0x44, 255]);
    }
}
