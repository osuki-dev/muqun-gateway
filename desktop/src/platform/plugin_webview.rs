//! Platform support for embedded plugin WebViews, helper process lifecycle, and
//! zero-copy `rune::NativeSurface` frame import (`dmabuf` + `memfd` fallback on
//! Linux; global `IOSurface` via `CVMetalTextureCache` on macOS).
#[cfg(target_os = "linux")]
use std::sync::Weak;
use std::{
    io,
    path::PathBuf,
    process::{Child, Command},
    sync::Arc,
    time::{Duration, Instant},
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::{io::Write, process::Stdio, sync::Mutex};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use serde_json::json;
use serde_json::Value;

#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_EDGE: u32 = 8192;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_FRAME_PIXELS: u64 = 16_777_216;
#[cfg(target_os = "linux")]
const RING_SLOTS: usize = 3;

#[cfg(target_os = "macos")]
#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    fn IOSurfaceLookup(csid: u32) -> *mut std::ffi::c_void;
}

#[cfg(target_os = "macos")]
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const std::ffi::c_void);
}

#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub(crate) enum HelperEvent {
    Metadata(Vec<u8>),
    Frame {
        width: u32,
        height: u32,
        transport: &'static str,
    },
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct HelperWriterInner {
    stream: Mutex<std::os::unix::net::UnixStream>,
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
struct HelperWriterInner;

#[derive(Clone)]
pub(crate) struct HelperWriter(Arc<HelperWriterInner>);

impl HelperWriter {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn new(stream: std::os::unix::net::UnixStream) -> Self {
        Self(Arc::new(HelperWriterInner {
            stream: Mutex::new(stream),
        }))
    }

    #[cfg(target_os = "linux")]
    fn downgrade(&self) -> WeakHelperWriter {
        WeakHelperWriter(Arc::downgrade(&self.0))
    }

    pub(crate) fn send_json(&self, value: &Value) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let mut line = serde_json::to_vec(value)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            line.push(b'\n');
            let mut guard = self.0.stream.lock().unwrap_or_else(|e| e.into_inner());
            guard.write_all(&line)?;
            guard.flush()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (&self.0, value);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "WebView IPC is unsupported on this platform",
            ))
        }
    }

    pub(crate) fn shutdown(&self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Ok(guard) = self.0.stream.lock() {
            let _ = guard.shutdown(std::net::Shutdown::Both);
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
struct WeakHelperWriter(Weak<HelperWriterInner>);

#[cfg(target_os = "linux")]
impl WeakHelperWriter {
    fn send_json(&self, value: &Value) {
        if let Some(inner) = self.0.upgrade() {
            let _ = HelperWriter(inner).send_json(value);
        }
    }
}

pub(crate) struct WebviewProcess {
    pub child: Child,
    pub writer: HelperWriter,
    pub render_node: Option<String>,
}

pub(crate) fn spawn_webview(
    mut helper: Command,
    surface: rune::NativeSurface,
    on_event: impl FnMut(HelperEvent) + Send + 'static,
    on_closed: impl FnOnce() + Send + 'static,
) -> Result<WebviewProcess, String> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;
        use std::os::unix::process::CommandExt;

        let (host_sock, child_sock) =
            UnixStream::pair().map_err(|e| format!("Could not create WebView IPC socket: {e}"))?;
        set_nosigpipe(host_sock.as_raw_fd());
        let read_sock = host_sock
            .try_clone()
            .map_err(|e| format!("Could not duplicate WebView IPC socket: {e}"))?;

        let child_fd = child_sock.as_raw_fd();
        unsafe {
            helper.pre_exec(move || {
                let flags = libc::fcntl(child_fd, libc::F_GETFD);
                if flags < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::fcntl(child_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let child = helper
            .arg("--ipc-fd")
            .arg(child_fd.to_string())
            .env("MUQUN_WEBVIEW_IPC_FD", child_fd.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .map_err(|e| format!("Could not start the WebView helper: {e}"))?;
        drop(child_sock);

        let writer = HelperWriter::new(host_sock);
        let reader_writer = writer.clone();
        std::thread::Builder::new()
            .name("muqun-webview-ipc".into())
            .spawn(move || {
                if run_ipc_reader(read_sock, reader_writer, surface, on_event).is_err() {
                    on_closed();
                }
            })
            .map_err(|e| format!("Could not spawn WebView IPC reader: {e}"))?;

        Ok(WebviewProcess {
            child,
            writer,
            render_node: preferred_render_node(),
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (&mut helper, surface, on_event, on_closed);
        Err("Embedded WebView is only supported on Linux and macOS".into())
    }
}

#[cfg(target_os = "linux")]
fn preferred_render_node() -> Option<String> {
    rune::native_surface::linux::import_target().map(|target| {
        target
            .render_node
            .unwrap_or_else(|| "/dev/dri/renderD128".to_owned())
    })
}

#[cfg(target_os = "macos")]
fn preferred_render_node() -> Option<String> {
    None
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn set_nosigpipe(fd: std::os::fd::RawFd) {
    #[cfg(target_os = "macos")]
    unsafe {
        let one: libc::c_int = 1;
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&raw const one).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    #[cfg(not(target_os = "macos"))]
    let _ = fd;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[repr(C)]
union CmsgSpace {
    buf: [u8; 64],
    _align: libc::cmsghdr,
}

#[cfg(target_os = "macos")]
fn control_len(n: usize) -> libc::socklen_t {
    n as libc::socklen_t
}

#[cfg(target_os = "linux")]
fn control_len(n: usize) -> usize {
    n
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn recv_flags() -> libc::c_int {
    #[cfg(target_os = "linux")]
    {
        libc::MSG_CMSG_CLOEXEC
    }
    #[cfg(target_os = "macos")]
    {
        0
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_exact_fd(fd: std::os::fd::RawFd, mut out: &mut [u8]) -> io::Result<()> {
    while !out.is_empty() {
        let n = unsafe { libc::read(fd, out.as_mut_ptr().cast(), out.len()) };
        if n > 0 {
            out = &mut out[n as usize..];
        } else if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "IPC EOF"));
        } else {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn recv_ipc_packet(fd: std::os::fd::RawFd) -> io::Result<(Vec<u8>, Vec<std::os::fd::OwnedFd>)> {
    use std::os::fd::{FromRawFd, OwnedFd, RawFd};

    let mut header = [0u8; 4];
    let mut iov = libc::iovec {
        iov_base: header.as_mut_ptr().cast(),
        iov_len: header.len(),
    };
    let mut cmsg_space = CmsgSpace { buf: [0u8; 64] };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = unsafe { cmsg_space.buf.as_mut_ptr().cast() };
    msg.msg_controllen = control_len(unsafe { cmsg_space.buf.len() });

    let n = loop {
        let r = unsafe { libc::recvmsg(fd, &raw mut msg, recv_flags()) };
        if r > 0 {
            break r as usize;
        }
        if r == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "IPC closed"));
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    };

    let mut fds = Vec::new();
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(cmsg) as *const u8;
                let end = (cmsg as *const u8).add((*cmsg).cmsg_len as usize);
                let count = (end.offset_from(data) as usize) / std::mem::size_of::<RawFd>();
                for i in 0..count {
                    let rfd = std::ptr::read_unaligned(data.cast::<RawFd>().add(i));
                    #[cfg(target_os = "macos")]
                    {
                        let flags = libc::fcntl(rfd, libc::F_GETFD);
                        if flags >= 0 {
                            let _ = libc::fcntl(rfd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                        }
                    }
                    fds.push(OwnedFd::from_raw_fd(rfd));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&raw const msg, cmsg);
        }
    }

    if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
        return Err(io::Error::other("SCM_RIGHTS control message truncated"));
    }

    if n < 4 {
        read_exact_fd(fd, &mut header[n..])?;
    }
    let len = u32::from_le_bytes(header) as usize;
    if !(1..=131_072).contains(&len) {
        return Err(io::Error::other("Invalid WebView IPC packet size"));
    }
    let mut body = vec![0u8; len];
    read_exact_fd(fd, &mut body)?;
    Ok((body, fds))
}

#[cfg(target_os = "linux")]
struct ShmMapping {
    ptr: *const u8,
    len: usize,
}

#[cfg(target_os = "linux")]
unsafe impl Send for ShmMapping {}

#[cfg(target_os = "linux")]
impl Drop for ShmMapping {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::munmap(self.ptr.cast_mut().cast(), self.len);
        }
    }
}

#[cfg(target_os = "linux")]
impl ShmMapping {
    fn map_read_only(fd: std::os::fd::OwnedFd, len: usize) -> Option<Self> {
        use std::os::fd::AsRawFd;
        if len == 0 {
            return None;
        }
        let actual = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
        unsafe {
            libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_SET);
        }
        if actual < 0 || (actual as usize) < len {
            return None;
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        Some(Self {
            ptr: ptr.cast::<u8>(),
            len,
        })
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

#[cfg(target_os = "linux")]
enum LinuxRing {
    Dmabuf {
        generation: u64,
        width: u32,
        height: u32,
        slots: [Arc<rune::native_surface::linux::DmabufBuffer>; RING_SLOTS],
    },
    Shm {
        generation: u64,
        width: u32,
        height: u32,
        slots: [ShmMapping; RING_SLOTS],
    },
}

/// Ensures every pushed `Dmabuf` slot is returned to the helper whether Rune's
/// GPU finishes copying it (`Ok`), rejects dmabuf import (`Err` -> `fallbackShm`),
/// or drops the frame before drawing because a newer frame superseded it.
#[cfg(target_os = "linux")]
struct SlotReleaseGuard {
    writer: WeakHelperWriter,
    generation: u64,
    slot: usize,
    acked: bool,
}

#[cfg(target_os = "linux")]
impl SlotReleaseGuard {
    fn finish(mut self, res: Result<(), String>) {
        self.acked = true;
        match res {
            Ok(()) => self.writer.send_json(&json!({
                "type": "releaseSlot",
                "generation": self.generation,
                "slot": self.slot,
            })),
            Err(_) => self.writer.send_json(&json!({
                "type": "fallbackShm",
                "generation": self.generation,
                "slot": self.slot,
            })),
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for SlotReleaseGuard {
    fn drop(&mut self) {
        if !self.acked {
            self.writer.send_json(&json!({
                "type": "releaseSlot",
                "generation": self.generation,
                "slot": self.slot,
            }));
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn valid_dimensions(width: u32, height: u32) -> bool {
    (1..=MAX_EDGE).contains(&width)
        && (1..=MAX_EDGE).contains(&height)
        && u64::from(width) * u64::from(height) <= MAX_FRAME_PIXELS
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_ipc_reader(
    read_sock: std::os::unix::net::UnixStream,
    writer: HelperWriter,
    surface: rune::NativeSurface,
    mut on_event: impl FnMut(HelperEvent),
) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    #[cfg(target_os = "linux")]
    let mut ring: Option<LinuxRing> = None;
    let mut seq_frame_id = 0u64;

    loop {
        let (body, fds) = recv_ipc_packet(read_sock.as_raw_fd())?;
        let msg: Value = serde_json::from_slice(&body)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        match msg["type"].as_str() {
            #[cfg(target_os = "linux")]
            Some("dmabufRing") => {
                use rune::native_surface::linux::{
                    DmabufBuffer, DmabufPlane, DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_LINEAR,
                };
                let generation = msg["generation"].as_u64().unwrap_or(0);
                let width = msg["width"].as_u64().unwrap_or(0) as u32;
                let height = msg["height"].as_u64().unwrap_or(0) as u32;
                let fourcc = msg["fourcc"]
                    .as_u64()
                    .unwrap_or(u64::from(DRM_FORMAT_ARGB8888)) as u32;
                let modifier = msg["modifier"].as_u64().unwrap_or(DRM_FORMAT_MOD_LINEAR);
                if !valid_dimensions(width, height) || fds.len() != RING_SLOTS {
                    let _ = writer.send_json(&json!({
                        "type": "fallbackShm",
                        "generation": generation,
                        "slot": 0,
                    }));
                    continue;
                }
                let strides: Vec<u32> = msg["strides"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_u64().map(|n| n as u32))
                            .collect()
                    })
                    .unwrap_or_default();
                let offsets: Vec<u32> = msg["offsets"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_u64().map(|n| n as u32))
                            .collect()
                    })
                    .unwrap_or_else(|| vec![0; RING_SLOTS]);
                if strides.len() != RING_SLOTS || offsets.len() != RING_SLOTS {
                    let _ = writer.send_json(&json!({
                        "type": "fallbackShm",
                        "generation": generation,
                        "slot": 0,
                    }));
                    continue;
                }
                let mut built = Vec::with_capacity(RING_SLOTS);
                for ((fd, stride), offset) in fds.into_iter().zip(strides).zip(offsets) {
                    let plane = DmabufPlane {
                        fd,
                        offset,
                        stride,
                        modifier,
                    };
                    match DmabufBuffer::new(plane, [width, height], fourcc) {
                        Ok(buf) => built.push(Arc::new(buf)),
                        Err(_) => {
                            built.clear();
                            break;
                        }
                    }
                }
                if let Ok(slots) = <[Arc<DmabufBuffer>; RING_SLOTS]>::try_from(built) {
                    ring = Some(LinuxRing::Dmabuf {
                        generation,
                        width,
                        height,
                        slots,
                    });
                } else {
                    let _ = writer.send_json(&json!({
                        "type": "fallbackShm",
                        "generation": generation,
                        "slot": 0,
                    }));
                }
            }
            #[cfg(target_os = "linux")]
            Some("shmRing") => {
                let generation = msg["generation"].as_u64().unwrap_or(0);
                let width = msg["width"].as_u64().unwrap_or(0) as u32;
                let height = msg["height"].as_u64().unwrap_or(0) as u32;
                if !valid_dimensions(width, height) || fds.len() != RING_SLOTS {
                    return Err(io::Error::other("Invalid shmRing descriptor"));
                }
                let expected_len = width as usize * height as usize * 4;
                let byte_len = msg["byteLen"].as_u64().unwrap_or(expected_len as u64) as usize;
                if byte_len != expected_len {
                    return Err(io::Error::other("Mismatched shmRing byte length"));
                }
                let mut mapped = Vec::with_capacity(RING_SLOTS);
                for fd in fds {
                    if let Some(m) = ShmMapping::map_read_only(fd, expected_len) {
                        mapped.push(m);
                    }
                }
                let slots = <[ShmMapping; RING_SLOTS]>::try_from(mapped)
                    .map_err(|_| io::Error::other("Failed to mmap shmRing slots"))?;
                ring = Some(LinuxRing::Shm {
                    generation,
                    width,
                    height,
                    slots,
                });
            }
            #[cfg(target_os = "linux")]
            Some("frame") => {
                let generation = msg["generation"].as_u64().unwrap_or(0);
                let slot = msg["slot"].as_u64().unwrap_or(usize::MAX as u64) as usize;
                seq_frame_id += 1;
                let frame_id = msg["frameId"].as_u64().unwrap_or(seq_frame_id);
                if slot >= RING_SLOTS {
                    continue;
                }
                match &ring {
                    Some(LinuxRing::Dmabuf {
                        generation: g,
                        width,
                        height,
                        slots,
                    }) if *g == generation => {
                        let (w, h) = (*width, *height);
                        let guard = SlotReleaseGuard {
                            writer: writer.downgrade(),
                            generation,
                            slot,
                            acked: false,
                        };
                        let dmabuf =
                            rune::native_surface::linux::Dmabuf::new(Arc::clone(&slots[slot]))
                                .on_read(move |res| guard.finish(res));
                        if surface.push_dmabuf(dmabuf, frame_id).is_ok() {
                            on_event(HelperEvent::Frame {
                                width: w,
                                height: h,
                                transport: "dmabuf",
                            });
                        } else {
                            let _ = writer.send_json(&json!({
                                "type": "fallbackShm",
                                "generation": generation,
                                "slot": slot,
                            }));
                        }
                    }
                    Some(LinuxRing::Shm {
                        generation: g,
                        width,
                        height,
                        slots,
                    }) if *g == generation => {
                        let (w, h) = (*width, *height);
                        let bytes = slots[slot].as_slice().to_vec();
                        let pushed = surface
                            .push_bytes(
                                rune::native_surface::ByteFrame {
                                    width: w,
                                    height: h,
                                    format: rune::native_surface::Format::Bgra,
                                    color: rune::native_surface::ColorInfo::default(),
                                    planes: [bytes, Vec::new()],
                                },
                                frame_id,
                            )
                            .is_ok();
                        let _ = writer.send_json(&json!({
                            "type": "releaseSlot",
                            "generation": generation,
                            "slot": slot,
                        }));
                        if pushed {
                            on_event(HelperEvent::Frame {
                                width: w,
                                height: h,
                                transport: "shm",
                            });
                        }
                    }
                    _ => {}
                }
            }
            #[cfg(target_os = "macos")]
            Some("iosurfaceFrame") => {
                let _ = fds;
                let generation = msg["generation"].as_u64().unwrap_or(0);
                let slot = msg["slot"].as_u64().unwrap_or(0) as u32;
                let iosurface_id = msg["iosurfaceId"].as_u64().unwrap_or(0) as u32;
                let width = msg["width"].as_u64().unwrap_or(0) as u32;
                let height = msg["height"].as_u64().unwrap_or(0) as u32;
                seq_frame_id += 1;
                let frame_id = msg["frameId"].as_u64().unwrap_or(seq_frame_id);

                let mut pushed = false;
                if valid_dimensions(width, height) && iosurface_id != 0 {
                    let raw = unsafe { IOSurfaceLookup(iosurface_id) };
                    if !raw.is_null() {
                        let pb = unsafe {
                            rune::native_surface::macos::PixelBuffer::from_iosurface(
                                raw,
                                rune::native_surface::ColorInfo::default(),
                            )
                        };
                        unsafe {
                            CFRelease(raw);
                        }
                        if let Ok(pixel_buffer) = pb {
                            pushed = surface.push(pixel_buffer, frame_id).is_ok();
                        }
                    }
                }
                let _ = writer.send_json(&json!({
                    "type": "releaseSlot",
                    "generation": generation,
                    "slot": slot,
                }));
                if pushed {
                    on_event(HelperEvent::Frame {
                        width,
                        height,
                        transport: "iosurface",
                    });
                }
            }
            _ => {
                let _ = fds;
                on_event(HelperEvent::Metadata(body));
            }
        }
    }
}

pub(crate) fn webview_helper() -> Option<PathBuf> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::fs::PermissionsExt;
        let is_exec = |path: &PathBuf| {
            path.is_absolute()
                && path
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        };
        if let Some(path) = std::env::var_os("MUQUN_WEBVIEW_HELPER") {
            let path = PathBuf::from(path);
            return is_exec(&path).then_some(path);
        }
        let exe = std::env::current_exe().ok()?;
        let sibling = exe.with_file_name("muqun-wry-embedded");
        if is_exec(&sibling) {
            return Some(sibling);
        }
        #[cfg(target_os = "macos")]
        {
            if let Some(helpers) = exe
                .parent()
                .and_then(|macos| macos.parent())
                .map(|contents| contents.join("Helpers").join("muqun-wry-embedded"))
            {
                if is_exec(&helpers) {
                    return Some(helpers);
                }
            }
        }
        None
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

// Keep the Unix group leader reserved until its children have been signalled.
// Reaping the leader with try_wait first would allow the kernel to reuse its PID.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn running(child: &mut Child) -> bool {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    unsafe {
        if libc::waitid(
            libc::P_PID,
            child.id(),
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        ) != 0
        {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            info.assume_init().si_pid() == 0
        }
        #[cfg(target_os = "macos")]
        {
            info.assume_init().si_pid == 0
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn running(child: &mut Child) -> bool {
    matches!(child.try_wait(), Ok(None))
}

pub(crate) fn stop(mut child: Child) {
    // The service contract uses EOF for orderly shutdown of its own backend.
    drop(child.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(2);
    while running(&mut child) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;

    fn send_test_packet(fd: i32, value: &Value, fds: &[i32]) {
        let payload = serde_json::to_vec(value).unwrap();
        let mut wire = Vec::with_capacity(4 + payload.len());
        wire.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        wire.extend_from_slice(&payload);
        if fds.is_empty() {
            unsafe {
                assert_eq!(
                    libc::send(fd, wire.as_ptr().cast(), wire.len(), libc::MSG_NOSIGNAL),
                    wire.len() as isize
                );
            }
            return;
        }
        let mut iov = libc::iovec {
            iov_base: wire.as_ptr().cast_mut().cast(),
            iov_len: wire.len(),
        };
        let mut cmsg_space = CmsgSpace { buf: [0u8; 64] };
        let data_bytes = std::mem::size_of_val(fds);
        let space = unsafe { libc::CMSG_SPACE(data_bytes as _) } as usize;
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = unsafe { cmsg_space.buf.as_mut_ptr().cast() };
        msg.msg_controllen = control_len(space);
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = control_len(libc::CMSG_LEN(data_bytes as _) as usize);
            std::ptr::copy_nonoverlapping(
                fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                data_bytes,
            );
            assert_eq!(
                libc::sendmsg(fd, &raw const msg, libc::MSG_NOSIGNAL),
                wire.len() as isize
            );
        }
    }

    #[test]
    fn shm_ring_pushes_bgra_frame_to_native_surface_and_acks_slot() {
        let (host, child) = UnixStream::pair().unwrap();
        let host_read = host.try_clone().unwrap();
        let writer = HelperWriter::new(host);
        let surface = rune::NativeSurface::new();
        let surface_check = surface.clone();
        let (ev_tx, ev_rx) = std::sync::mpsc::channel();

        let handle = std::thread::spawn(move || {
            let _ = run_ipc_reader(host_read, writer, surface, move |ev| {
                let _ = ev_tx.send(ev);
            });
        });

        let mut memfds = Vec::new();
        for fill in [0x11_u8, 0x22, 0x33] {
            let raw = unsafe { libc::memfd_create(c"test-shm".as_ptr(), libc::MFD_CLOEXEC) };
            assert!(raw >= 0);
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let data = [fill; 16];
            unsafe {
                assert_eq!(libc::ftruncate(fd.as_raw_fd(), 16), 0);
                assert_eq!(
                    libc::write(fd.as_raw_fd(), data.as_ptr().cast(), data.len()),
                    16
                );
            }
            memfds.push(fd);
        }

        send_test_packet(
            child.as_raw_fd(),
            &json!({
                "type": "shmRing",
                "generation": 7,
                "width": 2,
                "height": 2,
                "stride": 8,
                "byteLen": 16,
            }),
            &[
                memfds[0].as_raw_fd(),
                memfds[1].as_raw_fd(),
                memfds[2].as_raw_fd(),
            ],
        );
        send_test_packet(
            child.as_raw_fd(),
            &json!({"type": "frame", "generation": 7, "slot": 1, "frameId": 99}),
            &[],
        );

        match ev_rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            HelperEvent::Frame {
                width,
                height,
                transport,
            } => {
                assert_eq!((width, height, transport), (2, 2, "shm"));
            }
            HelperEvent::Metadata(_) => panic!("expected frame event"),
        }

        let mut ack_line = String::new();
        let mut child_reader = std::io::BufReader::new(child);
        child_reader.read_line(&mut ack_line).unwrap();
        let ack: Value = serde_json::from_str(&ack_line).unwrap();
        assert_eq!(
            ack,
            json!({"type": "releaseSlot", "generation": 7, "slot": 1})
        );
        assert_eq!(surface_check.latest().unwrap().id, 99);

        drop(child_reader);
        handle.join().unwrap();
    }

    #[test]
    #[ignore = "requires live Wayland/X11 display, WebKitGTK, and Vulkan GPU"]
    fn live_dmabuf_native_surface_end_to_end() {
        use rune::wgpu;
        use std::io::Read as _;
        use std::net::TcpListener;

        let helper_path = webview_helper().expect("MUQUN_WEBVIEW_HELPER or sibling helper missing");

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let adapter = rt
            .block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                ..Default::default()
            }))
            .expect("Vulkan adapter required");
        let info = adapter.get_info();
        assert!(
            adapter
                .features()
                .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF),
            "adapter {} lacks VULKAN_EXTERNAL_MEMORY_DMA_BUF",
            info.name
        );
        let (device, queue) = rt
            .block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("webview-live-e2e"),
                required_features: wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF,
                ..Default::default()
            }))
            .expect("Vulkan device required");
        rune::native_surface::note_device(&device, true);
        let render_node = preferred_render_node().expect("expected DRM render node");
        eprintln!("[live-e2e] GPU={} render_node={}", info.name, render_node);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let html = r#"<!doctype html><html><head><meta charset="utf-8"><style>
html,body{margin:0;width:100%;height:100%;overflow:hidden;background:midnightblue;}
#box{width:100vw;height:100vh;display:flex;align-items:center;justify-content:center;
font:700 48px sans-serif;color:white;background:crimson;}
#swatch{position:fixed;left:0;top:0;width:40vw;height:40vh;background:crimson;}
</style></head><body><div id="swatch"></div><div id="box">60FPS</div><script>
const colors=['crimson','seagreen','royalblue','darkorange'];
let n=0;
function step(){
  n++;
  document.getElementById('box').style.background=colors[n%colors.length];
  document.getElementById('box').textContent='FRAME '+n;
  if(n<90) requestAnimationFrame(step);
}
requestAnimationFrame(step);
</script></body></html>"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                html.len(),
                html
            );
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let surface = rune::NativeSurface::new();
        let (ev_tx, ev_rx) = std::sync::mpsc::channel();
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let closed_flag = Arc::clone(&closed);

        let t_spawn = Instant::now();
        let mut proc = spawn_webview(
            Command::new(&helper_path),
            surface.clone(),
            move |ev| {
                let _ = ev_tx.send((Instant::now(), ev));
            },
            move || {
                closed_flag.store(true, std::sync::atomic::Ordering::Release);
            },
        )
        .expect("spawn_webview failed");
        assert_eq!(proc.render_node.as_deref(), Some(render_node.as_str()));

        let url = format!("http://127.0.0.1:{port}/");
        proc.writer
            .send_json(&json!({
                "type": "open",
                "mode": "plugin",
                "url": url,
                "width": 1280,
                "height": 800,
                "scale": 2.0,
                "capabilities": ["cursor"],
                "renderNode": proc.render_node,
            }))
            .unwrap();

        let mut renderer = rune::native_surface::SurfaceRenderer::new(
            &device,
            wgpu::TextureFormat::Bgra8UnormSrgb,
        );
        let out_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("live-e2e-target"),
            size: wgpu::Extent3d {
                width: 64,
                height: 64,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8UnormSrgb,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let out_view = out_tex.create_view(&wgpu::TextureViewDescriptor::default());

        let mut dmabuf_frames = 0u64;
        let mut shm_frames = 0u64;
        let mut first_frame_ms = None;
        let mut stream_start = None;
        let mut stream_end = Instant::now();
        let mut import_us_total = 0.0f64;
        let mut requested_fallback = false;
        let mut sampled_rgba = None;

        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline && (dmabuf_frames < 45 || shm_frames < 5) {
            let Ok((arrived, ev)) = ev_rx.recv_timeout(Duration::from_millis(200)) else {
                continue;
            };
            let HelperEvent::Frame {
                width,
                height,
                transport,
            } = ev
            else {
                continue;
            };
            if (width, height) != (2560, 1600) {
                continue;
            }
            if first_frame_ms.is_none() {
                first_frame_ms = Some(arrived.duration_since(t_spawn).as_secs_f64() * 1000.0);
            }
            let t_imp = Instant::now();
            let draw = rune::native_surface::SurfaceDraw {
                surface: surface.clone(),
                fit: rune::SurfaceFit::Fill,
                place: rune::SurfacePlace::CENTRED,
                filter: rune::ImageFilter::Linear,
                before_instance: 0,
                rect: [0.0, 0.0, 64.0, 64.0],
                radii: [0.0; 4],
                clip: [0.0, 0.0, 64.0, 64.0],
                fade: [0; 4],
                opacity: 1.0,
            };
            renderer.prepare(&device, &queue, &[draw], (64, 64));
            assert_eq!(
                surface.last_error(),
                None,
                "NativeSurface reported import error"
            );
            assert_eq!(renderer.len(), 1);

            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("live-e2e-submit"),
            });
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("live-e2e-pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &out_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                renderer.draw(&mut pass, 0);
            }
            let sub = renderer.submit(&queue, encoder);
            let _ = device.poll(wgpu::PollType::Wait {
                submission_index: Some(sub),
                timeout: Some(Duration::from_secs(2)),
            });
            import_us_total += t_imp.elapsed().as_secs_f64() * 1_000_000.0;

            if sampled_rgba.is_none() && dmabuf_frames >= 25 {
                let readback = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("pixel-probe"),
                    size: 256,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                });
                let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("pixel-probe-enc"),
                });
                enc.copy_texture_to_buffer(
                    wgpu::TexelCopyTextureInfo {
                        texture: &out_tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d { x: 8, y: 8, z: 0 },
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyBufferInfo {
                        buffer: &readback,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(256),
                            rows_per_image: Some(1),
                        },
                    },
                    wgpu::Extent3d {
                        width: 1,
                        height: 1,
                        depth_or_array_layers: 1,
                    },
                );
                let idx = queue.submit([enc.finish()]);
                let slice = readback.slice(..4);
                slice.map_async(wgpu::MapMode::Read, |_| {});
                let _ = device.poll(wgpu::PollType::Wait {
                    submission_index: Some(idx),
                    timeout: Some(Duration::from_secs(2)),
                });
                let mapped = slice.get_mapped_range().unwrap();
                let px: [u8; 4] = mapped[..4].try_into().unwrap();
                drop(mapped);
                readback.unmap();
                sampled_rgba = Some(px);
            }

            if transport == "dmabuf" {
                if dmabuf_frames == 0 {
                    stream_start = Some(arrived);
                }
                dmabuf_frames += 1;
                stream_end = arrived;
                if dmabuf_frames == 45 && !requested_fallback {
                    requested_fallback = true;
                    proc.writer
                        .send_json(&json!({"type": "fallbackShm", "generation": 1, "slot": 0}))
                        .unwrap();
                }
            } else if transport == "shm" {
                shm_frames += 1;
            }
        }

        let _ = proc.writer.send_json(&json!({"type": "close"}));
        proc.writer.shutdown();
        let _ = proc.child.wait();

        assert!(
            !closed.load(std::sync::atomic::Ordering::Acquire) || dmabuf_frames >= 45,
            "helper closed unexpectedly"
        );
        assert!(
            dmabuf_frames >= 45,
            "expected >=45 dmabuf frames at 2560x1600, got {dmabuf_frames}"
        );
        assert!(
            shm_frames >= 5,
            "expected >=5 fallback shm frames at 2560x1600, got {shm_frames}"
        );
        let bgra = sampled_rgba.expect("expected GPU pixel readback");
        assert_eq!(bgra[3], 255, "expected opaque alpha, got BGRA={bgra:?}");
        assert!(
            (i16::from(bgra[0]) - 60).abs() <= 2
                && (i16::from(bgra[1]) - 20).abs() <= 2
                && (i16::from(bgra[2]) - 220).abs() <= 2,
            "expected BGRA ~(60, 20, 220, 255) for crimson, got {bgra:?}"
        );

        let elapsed_s = stream_end
            .duration_since(stream_start.unwrap())
            .as_secs_f64();
        let fps = (dmabuf_frames - 1) as f64 / elapsed_s.max(1e-6);
        let avg_import_us = import_us_total / (dmabuf_frames + shm_frames) as f64;
        eprintln!(
            "[live-e2e] PASS: first_frame={:.2}ms dmabuf_frames={} fps={:.1} (2560x1600) gpu_import_wait_avg={:.0}us shm_fallback_frames={} swatch_bgra={:?}",
            first_frame_ms.unwrap_or(-1.0),
            dmabuf_frames,
            fps,
            avg_import_us,
            shm_frames,
            bgra
        );
    }
}
