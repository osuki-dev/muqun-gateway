//! Framed Unix-domain socket IPC between `muqun-wry-embedded` and Desktop.
//! Outgoing helper messages carry a 4-byte little-endian byte length followed
//! by UTF-8 JSON and optional `SCM_RIGHTS` file descriptors (`dmabuf` / `shm`).
#[cfg(unix)]
use std::{
    fs::File,
    io::{self, BufReader},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::{Arc, Mutex},
};

#[cfg(unix)]
#[repr(C)]
union CmsgSpace {
    buf: [u8; 64],
    _align: libc::cmsghdr,
}

#[cfg(unix)]
#[derive(Clone)]
pub struct IpcSender(Arc<Mutex<OwnedFd>>);

#[cfg(unix)]
impl IpcSender {
    pub fn from_owned(fd: OwnedFd) -> Self {
        set_nosigpipe(fd.as_raw_fd());
        Self(Arc::new(Mutex::new(fd)))
    }

    pub fn send_json(&self, value: &serde_json::Value) -> io::Result<()> {
        self.send_json_with_fds(value, &[])
    }

    pub fn send_json_with_fds(&self, value: &serde_json::Value, fds: &[RawFd]) -> io::Result<()> {
        if fds.len() > 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too many SCM_RIGHTS fds",
            ));
        }
        let payload =
            serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if payload.is_empty() || payload.len() > 131_072 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "IPC message out of bounds",
            ));
        }
        let mut wire = Vec::with_capacity(4 + payload.len());
        wire.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        wire.extend_from_slice(&payload);

        let guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        send_framed(guard.as_raw_fd(), &wire, fds)
    }
}

#[cfg(unix)]
pub fn open_from_args_or_env() -> io::Result<(IpcSender, BufReader<File>)> {
    let raw_fd = parse_ipc_fd().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected --ipc-fd <fd> or MUQUN_WEBVIEW_IPC_FD",
        )
    })?;
    // Re-enable FD_CLOEXEC immediately so WebKit child processes never inherit
    // the Desktop IPC socket.
    let flags = unsafe { libc::fcntl(raw_fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(raw_fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let reader_fd = owned.try_clone()?;
    Ok((
        IpcSender::from_owned(owned),
        BufReader::new(File::from(reader_fd)),
    ))
}

#[cfg(unix)]
fn parse_ipc_fd() -> Option<RawFd> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--ipc-fd" {
            return args.next()?.parse::<RawFd>().ok().filter(|&fd| fd >= 0);
        }
        if let Some(rest) = arg.strip_prefix("--ipc-fd=") {
            return rest.parse::<RawFd>().ok().filter(|&fd| fd >= 0);
        }
    }
    std::env::var("MUQUN_WEBVIEW_IPC_FD")
        .ok()?
        .parse::<RawFd>()
        .ok()
        .filter(|&fd| fd >= 0)
}

#[cfg(unix)]
fn set_nosigpipe(fd: RawFd) {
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

#[cfg(unix)]
fn send_flags() -> libc::c_int {
    #[cfg(target_os = "linux")]
    {
        libc::MSG_NOSIGNAL
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

#[cfg(target_os = "macos")]
fn control_len(n: usize) -> libc::socklen_t {
    n as libc::socklen_t
}

#[cfg(not(target_os = "macos"))]
fn control_len(n: usize) -> usize {
    n
}

#[cfg(unix)]
fn send_framed(fd: RawFd, wire: &[u8], fds: &[RawFd]) -> io::Result<()> {
    let mut written = 0usize;
    if !fds.is_empty() {
        let mut iov = libc::iovec {
            iov_base: wire.as_ptr().cast_mut().cast(),
            iov_len: wire.len(),
        };
        let mut cmsg_space = CmsgSpace { buf: [0u8; 64] };
        let data_bytes = std::mem::size_of_val(fds);
        let space = unsafe { libc::CMSG_SPACE(data_bytes as _) } as usize;
        if space > unsafe { cmsg_space.buf.len() } {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "SCM_RIGHTS buffer overflow",
            ));
        }
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = unsafe { cmsg_space.buf.as_mut_ptr().cast() };
        msg.msg_controllen = control_len(space);

        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            if cmsg.is_null() {
                return Err(io::Error::other("missing CMSG_FIRSTHDR"));
            }
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = control_len(libc::CMSG_LEN(data_bytes as _) as usize);
            std::ptr::copy_nonoverlapping(
                fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                data_bytes,
            );
        }

        loop {
            let n = unsafe { libc::sendmsg(fd, &raw const msg, send_flags()) };
            if n > 0 {
                written = n as usize;
                break;
            }
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "IPC closed"));
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    while written < wire.len() {
        let rest = &wire[written..];
        let n = unsafe { libc::send(fd, rest.as_ptr().cast(), rest.len(), send_flags()) };
        if n > 0 {
            written += n as usize;
        } else if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "IPC closed"));
        } else {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    fn recv_test_packet(fd: RawFd) -> io::Result<(serde_json::Value, Vec<OwnedFd>)> {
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
        let n = unsafe { libc::recvmsg(fd, &raw mut msg, 0) };
        if n <= 0 {
            return Err(io::Error::last_os_error());
        }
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
                        fds.push(OwnedFd::from_raw_fd(rfd));
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&raw const msg, cmsg);
            }
        }
        let mut got = n as usize;
        while got < 4 {
            let r = unsafe { libc::read(fd, header[got..].as_mut_ptr().cast(), 4 - got) };
            assert!(r > 0);
            got += r as usize;
        }
        let len = u32::from_le_bytes(header) as usize;
        let mut body = vec![0u8; len];
        let mut off = 0;
        while off < len {
            let r = unsafe { libc::read(fd, body[off..].as_mut_ptr().cast(), len - off) };
            assert!(r > 0);
            off += r as usize;
        }
        Ok((serde_json::from_slice(&body).unwrap(), fds))
    }

    #[test]
    fn framed_json_and_scm_rights_preserve_boundaries_over_stream_socket() {
        let (host, child) = UnixStream::pair().unwrap();
        let sender = IpcSender::from_owned(OwnedFd::from(child));

        let (p0_r, mut p0_w) = UnixStream::pair().unwrap();
        let (p1_r, _) = UnixStream::pair().unwrap();
        let (p2_r, _) = UnixStream::pair().unwrap();
        p0_w.write_all(b"ok").unwrap();

        sender
            .send_json_with_fds(
                &json!({"type": "shmRing", "generation": 1}),
                &[p0_r.as_raw_fd(), p1_r.as_raw_fd(), p2_r.as_raw_fd()],
            )
            .unwrap();
        sender
            .send_json(&json!({"type": "frame", "generation": 1, "slot": 0}))
            .unwrap();
        drop(p0_r);

        let (ring_msg, fds) = recv_test_packet(host.as_raw_fd()).unwrap();
        assert_eq!(ring_msg["type"], "shmRing");
        assert_eq!(fds.len(), 3);
        let mut check = [0u8; 2];
        File::from(fds.into_iter().next().unwrap())
            .read_exact(&mut check)
            .unwrap();
        assert_eq!(&check, b"ok");

        let (frame_msg, frame_fds) = recv_test_packet(host.as_raw_fd()).unwrap();
        assert_eq!(frame_msg["type"], "frame");
        assert!(frame_fds.is_empty());
    }
}
