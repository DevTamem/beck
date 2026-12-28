#[cfg(windows)]
mod imp {
    use std::ffi::OsStr;
    use std::iter::once;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use windows::core::{w, PCWSTR};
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
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Power::{IsPwrSuspendAllowed, SetSuspendState};
    use windows::Win32::System::Shutdown::LockWorkStation;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE,
        VK_MEDIA_PREV_TRACK, VK_MEDIA_STOP, VK_VOLUME_DOWN, VK_VOLUME_MUTE, VK_VOLUME_UP,
    };
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, PostMessageW, SetWindowLongPtrW, GWL_EXSTYLE, HWND_BROADCAST,
        SC_MONITORPOWER, SW_SHOWNORMAL, WM_SYSCOMMAND, WS_EX_NOACTIVATE,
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

    pub fn volume_mute() -> Result<(), String> {
        send_vk(VK_VOLUME_MUTE, 1)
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

        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let should_uninit = hr == S_OK || hr == S_FALSE;
            if hr.is_err() && hr != RPC_E_CHANGED_MODE {
                return Err(format!("COM initialization failed: {hr}"));
            }

            let result = (|| -> Result<(), String> {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                        .map_err(|e| format!("Failed to create MMDeviceEnumerator: {e}"))?;
                let device = enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .map_err(|e| format!("Failed to get default audio output device: {e}"))?;
                let endpoint: IAudioEndpointVolume = device
                    .Activate(CLSCTX_ALL, None)
                    .map_err(|e| format!("Failed to activate IAudioEndpointVolume: {e}"))?;
                endpoint
                    .SetMasterVolumeLevelScalar(scalar, std::ptr::null())
                    .map_err(|e| format!("Failed to set master volume: {e}"))?;
                Ok(())
            })();

            if should_uninit {
                CoUninitialize();
            }

            result
        }
    }

    pub fn open_url_or_uri(target: &str) -> Result<(), String> {
        if target.chars().any(|c| c.is_control()) {
            return Err("Refused to open URL containing control characters".to_string());
        }

        let wide: Vec<u16> = OsStr::new(target).encode_wide().chain(once(0)).collect();
        let ret = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide.as_ptr()),
                None,
                None,
                SW_SHOWNORMAL,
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

    pub fn lock_workstation() -> Result<(), String> {
        unsafe { LockWorkStation().map_err(|e| format!("LockWorkStation failed: {e}")) }
    }

    fn trigger_modern_standby() -> Result<(), String> {
        unsafe {
            PostMessageW(
                Some(HWND_BROADCAST),
                WM_SYSCOMMAND,
                WPARAM(SC_MONITORPOWER as usize),
                LPARAM(2),
            )
            .map_err(|e| format!("Modern Standby trigger failed: {e}"))
        }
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
    pub fn volume_mute() -> Result<(), String> {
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
    pub fn open_url_or_uri(_target: &str) -> Result<(), String> {
        Err("ShellExecuteW requires Windows".to_string())
    }
    pub fn lock_workstation() -> Result<(), String> {
        Err("LockWorkStation requires Windows".to_string())
    }
    pub fn sleep_computer() -> Result<(), String> {
        Err("SetSuspendState requires Windows".to_string())
    }
    pub fn apply_no_activate(_hwnd_raw: isize) {}
}

pub use imp::*;
