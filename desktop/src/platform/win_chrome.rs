//! Windows shell integration helpers (first-run Desktop shortcut).

pub fn ensure_desktop_shortcut() {
    imp::ensure_desktop_shortcut();
}

#[cfg(windows)]
mod imp {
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
    pub fn ensure_desktop_shortcut() {}
}
