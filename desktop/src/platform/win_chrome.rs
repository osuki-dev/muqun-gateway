//! Windows window chrome DWM needs to match the app's look.
//!
//! Rune's custom titlebar draws no native frame, but the window itself stays
//! square and Windows 11 draws its 1 px frame line around a transparent
//! DirectComposition surface. The app paints rounded panels on that surface,
//! so ask DWM to round the window corners and drop the frame line.

pub fn round_window() {
    imp::round_window();
}

pub fn ensure_desktop_shortcut() {
    imp::ensure_desktop_shortcut();
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::time::Duration;

    type EnumWindowsProc = unsafe extern "system" fn(isize, isize) -> i32;

    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(callback: EnumWindowsProc, lparam: isize) -> i32;
        fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
        fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
    }

    const GWL_STYLE: i32 = -16;
    /// `WS_CAPTION` = `WS_BORDER | WS_DLGFRAME`: the app's top-level window keeps
    /// it for its custom frame, while Rune's helper windows do not.
    const WS_CAPTION: u32 = 0x00C0_0000;

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: isize,
            attribute: u32,
            value: *const c_void,
            size: u32,
        ) -> i32;
    }

    const DWMWA_NCRENDERING_POLICY: u32 = 2;
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMNCRP_DISABLED: u32 = 2;
    const DWMWCP_ROUND: i32 = 2;
    const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;

    unsafe extern "system" fn style_our_window(hwnd: isize, lparam: isize) -> i32 {
        let mut pid = 0u32;
        // SAFETY: both calls take a window handle this process enumerated.
        let (owner, style) = unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
            (pid, GetWindowLongPtrW(hwnd, GWL_STYLE) as u32)
        };
        let _ = owner;
        if pid == std::process::id() && style & WS_CAPTION == WS_CAPTION {
            let round = DWMWCP_ROUND;
            let none = DWMWA_COLOR_NONE;
            let nc_off = DWMNCRP_DISABLED;
            // SAFETY: valid attributes with correctly sized value pointers;
            // failures only leave the default DWM chrome in place.
            let corner_hr = unsafe {
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    (&round as *const i32).cast(),
                    4,
                )
            };
            let border_hr = unsafe {
                DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, (&none as *const u32).cast(), 4)
            };
            // DWM otherwise paints a 1 px frame line along the top edge of a
            // borderless `WS_CAPTION` window; the app draws its own panels.
            let nc_hr = unsafe {
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_NCRENDERING_POLICY,
                    (&nc_off as *const u32).cast(),
                    4,
                )
            };
            tracing::debug!(hwnd, corner_hr, border_hr, nc_hr, "styled window corners");
            unsafe {
                *(lparam as *mut bool) = true;
            }
        }
        1
    }

    pub fn round_window() {
        // The window exists only once Rune's event loop opens it, and Rune may
        // create more top-level windows later (dialogs, floating panels), so
        // keep styling every matching window for the life of the process.
        let _ = std::thread::Builder::new()
            .name("muqun-win-chrome".into())
            .spawn(|| loop {
                let mut done = false;
                // SAFETY: `style_our_window` is a valid callback and `done`
                // stays alive for the call.
                let enumerated =
                    unsafe { EnumWindows(style_our_window, (&mut done as *mut bool) as isize) };
                let _ = (enumerated, done);
                std::thread::sleep(Duration::from_millis(500));
            });
    }

    /// Create `Muqun.lnk` on the Desktop on first run, the shortcut an
    /// installer would place there; uses the icon embedded in the exe.
    pub fn ensure_desktop_shortcut() {
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let Some(desktop) = dirs::desktop_dir() else {
            return;
        };
        let link = desktop.join("Muqun.lnk");
        if link.is_file() {
            return;
        }
        let Some(folder) = exe.parent() else {
            return;
        };
        let quote = |path: &std::path::Path| path.to_string_lossy().replace('\'', "''");
        let script = format!(
            "$ws = New-Object -ComObject WScript.Shell; \
             $s = $ws.CreateShortcut('{}'); \
             $s.TargetPath = '{}'; \
             $s.WorkingDirectory = '{}'; \
             $s.IconLocation = '{},0'; \
             $s.Description = 'Muqun'; \
             $s.Save()",
            quote(&link),
            quote(&exe),
            quote(folder),
            quote(&exe),
        );
        let mut command = std::process::Command::new("powershell");
        command
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                &script,
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
        let _ = command.status();
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn round_window() {}
    pub fn ensure_desktop_shortcut() {}
}
