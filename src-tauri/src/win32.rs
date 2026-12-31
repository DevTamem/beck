#[cfg(windows)]
mod imp {
    use std::ffi::OsStr;
    use std::iter::once;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use windows::core::{w, Interface, BSTR, PCWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_NOT_ALL_ASSIGNED, ERROR_NOT_SUPPORTED, HANDLE, HWND,
        LPARAM, LUID, RPC_E_CHANGED_MODE, S_FALSE, S_OK, WPARAM,
    };
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
        SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, IDispatch, IServiceProvider, CLSCTX_ALL,
        CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Power::{IsPwrSuspendAllowed, SetSuspendState};
    use windows::Win32::System::Shutdown::LockWorkStation;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE,
        VK_MEDIA_PREV_TRACK, VK_MEDIA_STOP, VK_VOLUME_DOWN, VK_VOLUME_UP,
    };
    use windows::Win32::UI::Shell::{
        IShellBrowser, IShellDispatch2, IShellFolderViewDual, IShellView, IShellWindows,
        SID_STopLevelBrowser, ShellExecuteW, ShellWindows, SVGIO_BACKGROUND, SWC_DESKTOP,
        SWFO_NEEDDISPATCH,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, PostMessageW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE,
        HWND_BROADCAST, SC_MONITORPOWER, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOZORDER,
        SW_HIDE, SW_SHOWNORMAL, WM_SYSCOMMAND, WS_EX_NOACTIVATE,
    };

    fn send_vk(vk: VIRTUAL_KEY, count: usize) -> Result<(), String> {
        let down = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: KEYEVENTF_EXTENDEDKEY,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let up = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let pair = [down, up];
        let input_size = size_of::<INPUT>() as i32;

        for _ in 0..count {
            let sent = unsafe { SendInput(&pair, input_size) };
            if sent != pair.len() as u32 {
                return Err("Win32 SendInput failed to inject media/volume key".to_string());
            }
        }
        Ok(())
    }

    pub fn media_play_pause() -> Result<(), String> {
        send_vk(VK_MEDIA_PLAY_PAUSE, 1)
    }

    pub fn media_next_track() -> Result<(), String> {
        send_vk(VK_MEDIA_NEXT_TRACK, 1)
    }

    pub fn media_prev_track() -> Result<(), String> {
        send_vk(VK_MEDIA_PREV_TRACK, 1)
    }

    pub fn media_stop() -> Result<(), String> {
        send_vk(VK_MEDIA_STOP, 1)
    }

    pub fn is_media_playing() -> Option<bool> {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const SMTC_QUERY_SCRIPT: &str = concat!(
            "Add-Type -AssemblyName System.Runtime.WindowsRuntime;",
            "$g=([System.WindowsRuntimeSystemExtensions].GetMethods()|Where-Object{$_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'})[0];",
            "function A($t,$r){$nt=$g.MakeGenericMethod($r).Invoke($null,@($t));$nt.Wait(2000)|Out-Null;$nt.Result}",
            "[Windows.Media.Control.GlobalSystemMediaTransportControlsSessionManager,Windows.Media.Control,ContentType=WindowsRuntime]|Out-Null;",
            "$m=A ([Windows.Media.Control.GlobalSystemMediaTransportControlsSessionManager]::RequestAsync()) ([Windows.Media.Control.GlobalSystemMediaTransportControlsSessionManager]);",
            "$playing=$false;",
            "$cur=$m.GetCurrentSession();",
            "if($cur -and $cur.GetPlaybackInfo().PlaybackStatus -eq 'Playing'){$playing=$true}",
            "foreach($s in $m.GetSessions()){if($s.SourceAppUserModelId -match 'spotify' -and $s.GetPlaybackInfo().PlaybackStatus -eq 'Playing'){$playing=$true}}",
            "if($playing){Write-Output 'PLAYING'}else{Write-Output 'NOT_PLAYING'}"
        );

        let output = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", SMTC_QUERY_SCRIPT])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;

        if !output.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        match stdout.trim() {
            "PLAYING" => Some(true),
            "NOT_PLAYING" => Some(false),
            _ => None,
        }
    }

    fn with_default_audio_endpoint<T>(
        f: impl FnOnce(&IAudioEndpointVolume) -> Result<T, String>,
    ) -> Result<T, String> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let should_uninit = hr == S_OK || hr == S_FALSE;
            if hr.is_err() && hr != RPC_E_CHANGED_MODE {
                return Err(format!("COM initialization failed: {hr}"));
            }

            let result = (|| -> Result<T, String> {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                        .map_err(|e| format!("Failed to create MMDeviceEnumerator: {e}"))?;
                let device = enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .map_err(|e| format!("Failed to get default audio output device: {e}"))?;
                let endpoint: IAudioEndpointVolume = device
                    .Activate(CLSCTX_ALL, None)
                    .map_err(|e| format!("Failed to activate IAudioEndpointVolume: {e}"))?;
                f(&endpoint)
            })();

            if should_uninit {
                CoUninitialize();
            }

            result
        }
    }

    pub fn is_master_muted() -> Result<bool, String> {
        with_default_audio_endpoint(|endpoint| unsafe {
            let current = endpoint
                .GetMute()
                .map_err(|e| format!("Failed to query master mute state: {e}"))?;
            Ok(current.as_bool())
        })
    }

    pub fn set_master_mute(muted: bool) -> Result<(), String> {
        with_default_audio_endpoint(|endpoint| unsafe {
            endpoint
                .SetMute(muted, std::ptr::null())
                .map_err(|e| format!("Failed to set master mute: {e}"))
        })
    }

    pub fn volume_mute() -> Result<bool, String> {
        with_default_audio_endpoint(|endpoint| unsafe {
            let current = endpoint
                .GetMute()
                .map_err(|e| format!("Failed to query master mute state: {e}"))?;
            let next = !current.as_bool();
            endpoint
                .SetMute(next, std::ptr::null())
                .map_err(|e| format!("Failed to toggle master mute: {e}"))?;
            Ok(next)
        })
    }

    pub fn volume_up_step() -> Result<(), String> {
        send_vk(VK_VOLUME_UP, 5)
    }

    pub fn volume_down_step() -> Result<(), String> {
        send_vk(VK_VOLUME_DOWN, 5)
    }

    pub fn set_master_volume(percent: u8) -> Result<(), String> {
        let clamped = percent.min(100);
        let scalar = (clamped as f32) / 100.0;

        with_default_audio_endpoint(|endpoint| unsafe {
            endpoint
                .SetMasterVolumeLevelScalar(scalar, std::ptr::null())
                .map_err(|e| format!("Failed to set master volume: {e}"))
        })
    }

    fn shell_execute_via_explorer(
        file: &str,
        args: Option<&str>,
        cwd: Option<&str>,
        show_hidden: bool,
    ) -> Result<(), String> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let should_uninit = hr == S_OK || hr == S_FALSE;
            if hr.is_err() && hr != RPC_E_CHANGED_MODE {
                return Err(format!("COM initialization failed: {hr}"));
            }

            let result = (|| -> Result<(), String> {
                let shell_windows: IShellWindows =
                    CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)
                        .map_err(|e| format!("CoCreateInstance(ShellWindows) failed: {e}"))?;
                let mut hwnd = 0i32;
                let empty = VARIANT::default();
                let desktop_disp = shell_windows
                    .FindWindowSW(&empty, &empty, SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH)
                    .map_err(|e| format!("IShellWindows::FindWindowSW(SWC_DESKTOP) failed: {e}"))?;
                let service_provider: IServiceProvider = desktop_disp
                    .cast()
                    .map_err(|e| format!("cast to IServiceProvider failed: {e}"))?;
                let browser: IShellBrowser = service_provider
                    .QueryService(&SID_STopLevelBrowser)
                    .map_err(|e| format!("QueryService(SID_STopLevelBrowser) failed: {e}"))?;
                let view: IShellView = browser
                    .QueryActiveShellView()
                    .map_err(|e| format!("QueryActiveShellView failed: {e}"))?;
                let folder_disp: IDispatch = view
                    .GetItemObject(SVGIO_BACKGROUND)
                    .map_err(|e| format!("GetItemObject(SVGIO_BACKGROUND) failed: {e}"))?;
                let folder_view: IShellFolderViewDual = folder_disp
                    .cast()
                    .map_err(|e| format!("cast to IShellFolderViewDual failed: {e}"))?;
                let app_disp: IDispatch = folder_view
                    .Application()
                    .map_err(|e| format!("IShellFolderViewDual::Application failed: {e}"))?;
                let shell_dispatch: IShellDispatch2 = app_disp
                    .cast()
                    .map_err(|e| format!("cast to IShellDispatch2 failed: {e}"))?;

                let file_bstr = BSTR::from(file);
                let v_args = VARIANT::from(BSTR::from(args.unwrap_or("")));
                let v_dir = VARIANT::from(BSTR::from(cwd.unwrap_or("")));
                let v_op = VARIANT::from(BSTR::from("open"));
                let show_cmd = if show_hidden { SW_HIDE.0 } else { SW_SHOWNORMAL.0 };
                let v_show = VARIANT::from(show_cmd);

                shell_dispatch
                    .ShellExecute(&file_bstr, &v_args, &v_dir, &v_op, &v_show)
                    .map_err(|e| format!("IShellDispatch2::ShellExecute failed: {e}"))?;
                Ok(())
            })();

            if should_uninit {
                CoUninitialize();
            }

            result
        }
    }

    fn shell_execute_direct(
        file: &str,
        args: Option<&str>,
        cwd: Option<&str>,
        show_hidden: bool,
    ) -> Result<(), String> {
        let wide_file: Vec<u16> = OsStr::new(file).encode_wide().chain(once(0)).collect();
        let wide_args: Option<Vec<u16>> =
            args.map(|a| OsStr::new(a).encode_wide().chain(once(0)).collect());
        let wide_cwd: Option<Vec<u16>> =
            cwd.map(|d| OsStr::new(d).encode_wide().chain(once(0)).collect());

        let args_ptr = wide_args
            .as_ref()
            .map(|v| PCWSTR(v.as_ptr()))
            .unwrap_or(PCWSTR::null());
        let cwd_ptr = wide_cwd
            .as_ref()
            .map(|v| PCWSTR(v.as_ptr()))
            .unwrap_or(PCWSTR::null());
        let show = if show_hidden { SW_HIDE } else { SW_SHOWNORMAL };

        let ret = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide_file.as_ptr()),
                args_ptr,
                cwd_ptr,
                show,
            )
        };

        if (ret.0 as isize) <= 32 {
            return Err(format!(
                "ShellExecuteW failed to open target (code {})",
                ret.0 as isize
            ));
        }
        Ok(())
    }

    pub fn launch_via_explorer(
        file: &str,
        args: Option<&str>,
        cwd: Option<&str>,
        show_hidden: bool,
    ) -> Result<(), String> {
        if file.chars().any(|c| c.is_control())
            || args.is_some_and(|a| a.chars().any(|c| c.is_control()))
            || cwd.is_some_and(|d| d.chars().any(|c| c.is_control()))
        {
            return Err("Refused to launch target containing control characters".to_string());
        }

        match shell_execute_via_explorer(file, args, cwd, show_hidden) {
            Ok(()) => Ok(()),
            Err(err) => {
                eprintln!(
                    "[win32] Explorer shell delegation failed ({err}); falling back to ShellExecuteW"
                );
                shell_execute_direct(file, args, cwd, show_hidden)
            }
        }
    }

    pub fn open_url_or_uri(target: &str) -> Result<(), String> {
        if target.chars().any(|c| c.is_control()) {
            return Err("Refused to open URL containing control characters".to_string());
        }
        launch_via_explorer(target, None, None, false)
    }

    fn enable_shutdown_privilege() -> Result<(), String> {
        unsafe {
            let mut token = HANDLE::default();
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )
            .map_err(|e| format!("OpenProcessToken failed: {e}"))?;

            let result = (|| -> Result<(), String> {
                let mut luid = LUID::default();
                LookupPrivilegeValueW(None, SE_SHUTDOWN_NAME, &mut luid)
                    .map_err(|e| format!("LookupPrivilegeValueW(SE_SHUTDOWN_NAME) failed: {e}"))?;

                let tp = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES {
                        Luid: luid,
                        Attributes: SE_PRIVILEGE_ENABLED,
                    }],
                };

                AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None)
                    .map_err(|e| format!("AdjustTokenPrivileges failed: {e}"))?;

                let err = GetLastError();
                if err == ERROR_NOT_ALL_ASSIGNED {
                    return Err("SeShutdownPrivilege not assigned to process token".to_string());
                }
                Ok(())
            })();

            let _ = CloseHandle(token);
            result
        }
    }

    pub fn is_process_running(exe_name: &str) -> bool {
        let trimmed = exe_name.trim();
        if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
            return false;
        }
        let target = if trimmed.to_ascii_lowercase().ends_with(".exe") {
            trimmed.to_ascii_lowercase()
        } else {
            format!("{}.exe", trimmed.to_ascii_lowercase())
        };

        unsafe {
            let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
                return false;
            };
            let mut entry = PROCESSENTRY32W {
                dwSize: size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            let mut found = false;
            if Process32FirstW(snapshot, &mut entry).is_ok() {
                loop {
                    let nul_pos = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let name = String::from_utf16_lossy(&entry.szExeFile[..nul_pos]);
                    if name.eq_ignore_ascii_case(&target) {
                        found = true;
                        break;
                    }
                    if Process32NextW(snapshot, &mut entry).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snapshot);
            found
        }
    }

    pub fn close_process(exe_name: &str, force: bool) -> Result<(), String> {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let trimmed = exe_name.trim();
        if trimmed.is_empty()
            || trimmed.chars().any(|c| c.is_control())
            || trimmed.contains('\\')
            || trimmed.contains('/')
            || trimmed.starts_with('-')
        {
            return Err(format!("Invalid process name '{exe_name}'"));
        }
        let normalized = if trimmed.to_ascii_lowercase().ends_with(".exe") {
            trimmed.to_string()
        } else {
            format!("{trimmed}.exe")
        };
        if normalized.eq_ignore_ascii_case("beck.exe") {
            return Err("Refused to terminate beck.exe".to_string());
        }

        let mut cmd = Command::new("taskkill");
        if force {
            cmd.args(["/F", "/IM", &normalized]);
        } else {
            cmd.args(["/IM", &normalized]);
        }
        let status = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(|e| format!("Failed to run taskkill for {normalized}: {e}"))?;

        if !status.success() {
            return Err(format!(
                "taskkill failed for {normalized} (exit {:?})",
                status.code()
            ));
        }
        Ok(())
    }

    pub fn lock_workstation() -> Result<(), String> {
        unsafe { LockWorkStation().map_err(|e| format!("LockWorkStation failed: {e}")) }
    }

    pub fn display_off() -> Result<(), String> {
        unsafe {
            PostMessageW(
                Some(HWND_BROADCAST),
                WM_SYSCOMMAND,
                WPARAM(SC_MONITORPOWER as usize),
                LPARAM(2),
            )
            .map_err(|e| format!("Display off broadcast failed: {e}"))
        }
    }

    fn trigger_modern_standby() -> Result<(), String> {
        display_off().map_err(|e| format!("Modern Standby trigger failed: {e}"))
    }

    pub fn sleep_computer() -> Result<(), String> {
        if !unsafe { IsPwrSuspendAllowed() } {
            return trigger_modern_standby();
        }

        if let Err(err) = enable_shutdown_privilege() {
            eprintln!("Warning: could not enable SeShutdownPrivilege: {err}");
        }

        let ok = unsafe { SetSuspendState(false, false, false) };
        if !ok {
            let err = unsafe { GetLastError() };
            if err == ERROR_NOT_SUPPORTED {
                return trigger_modern_standby();
            }
            eprintln!("SetSuspendState failed with Win32 error code {}", err.0);
            return Err(format!("SetSuspendState failed (Win32 error {})", err.0));
        }
        Ok(())
    }

    pub fn apply_no_activate(hwnd_raw: isize) {
        if hwnd_raw == 0 {
            return;
        }
        let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
        unsafe {
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let target = ex_style | (WS_EX_NOACTIVATE.0 as isize);
            if target != ex_style {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, target);
            }
        }
    }

    pub fn set_window_bounds_no_activate(
        hwnd_raw: isize,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> bool {
        if hwnd_raw == 0 || width <= 0 || height <= 0 {
            return false;
        }
        let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                x,
                y,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            )
            .is_ok()
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn media_play_pause() -> Result<(), String> {
        Err("Media controls require Windows".to_string())
    }
    pub fn media_next_track() -> Result<(), String> {
        Err("Media controls require Windows".to_string())
    }
    pub fn media_prev_track() -> Result<(), String> {
        Err("Media controls require Windows".to_string())
    }
    pub fn media_stop() -> Result<(), String> {
        Err("Media controls require Windows".to_string())
    }
    pub fn is_media_playing() -> Option<bool> {
        None
    }
    pub fn is_master_muted() -> Result<bool, String> {
        Err("Volume controls require Windows".to_string())
    }
    pub fn set_master_mute(_muted: bool) -> Result<(), String> {
        Err("Volume controls require Windows".to_string())
    }
    pub fn volume_mute() -> Result<bool, String> {
        Err("Volume controls require Windows".to_string())
    }
    pub fn volume_up_step() -> Result<(), String> {
        Err("Volume controls require Windows".to_string())
    }
    pub fn volume_down_step() -> Result<(), String> {
        Err("Volume controls require Windows".to_string())
    }
    pub fn set_master_volume(_percent: u8) -> Result<(), String> {
        Err("Volume controls require Windows".to_string())
    }
    pub fn launch_via_explorer(
        _file: &str,
        _args: Option<&str>,
        _cwd: Option<&str>,
        _show_hidden: bool,
    ) -> Result<(), String> {
        Err("Explorer shell launching requires Windows".to_string())
    }
    pub fn open_url_or_uri(_target: &str) -> Result<(), String> {
        Err("ShellExecuteW requires Windows".to_string())
    }
    pub fn is_process_running(_exe_name: &str) -> bool {
        false
    }
    pub fn close_process(_exe_name: &str, _force: bool) -> Result<(), String> {
        Err("Process termination requires Windows".to_string())
    }
    pub fn lock_workstation() -> Result<(), String> {
        Err("LockWorkStation requires Windows".to_string())
    }
    pub fn display_off() -> Result<(), String> {
        Err("Display off requires Windows".to_string())
    }
    pub fn sleep_computer() -> Result<(), String> {
        Err("SetSuspendState requires Windows".to_string())
    }
    pub fn apply_no_activate(_hwnd_raw: isize) {}
    pub fn set_window_bounds_no_activate(
        _hwnd_raw: isize,
        _x: i32,
        _y: i32,
        _width: i32,
        _height: i32,
    ) -> bool {
        false
    }
}

pub use imp::*;
