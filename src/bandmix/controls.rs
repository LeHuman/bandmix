use std::ops::{Deref, DerefMut};

use anyhow::Result;
use souvlaki::{MediaControls, PlatformConfig};

pub struct MediaControlsSession {
    controls: MediaControls,

    // Field order is intentional: Rust drops `controls` before `_window`,
    // allowing Souvlaki to detach from SMTC before the HWND is destroyed.
    #[cfg(target_os = "windows")]
    _window: HiddenSmtcWindow,
}

impl Deref for MediaControlsSession {
    type Target = MediaControls;

    fn deref(&self) -> &Self::Target {
        &self.controls
    }
}

impl DerefMut for MediaControlsSession {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.controls
    }
}

pub fn get_media_controls() -> Result<MediaControlsSession> {
    #[cfg(not(target_os = "windows"))]
    let hwnd = None;

    #[cfg(target_os = "windows")]
    let window = HiddenSmtcWindow::new()?;

    #[cfg(target_os = "windows")]
    let hwnd = Some(window.0 .0);

    let config = PlatformConfig {
        dbus_name: "bandmix",
        display_name: "BandMix",
        hwnd,
    };

    Ok(MediaControlsSession {
        controls: MediaControls::new(config)?,

        #[cfg(target_os = "windows")]
        _window: window,
    })
}

impl MediaControlsSession {
    /// Must be called periodically on the same OS thread that created the
    /// hidden window.
    pub fn pump_platform_events(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            return pump_windows_messages();
        }

        #[cfg(not(target_os = "windows"))]
        {
            true
        }
    }
}

#[cfg(target_os = "windows")]
struct HiddenSmtcWindow(windows::Win32::Foundation::HWND);

#[cfg(target_os = "windows")]
impl HiddenSmtcWindow {
    fn new() -> Result<Self> {
        use std::mem;

        use windows::{
            core::Error,
            Win32::{
                Foundation::HINSTANCE,
                System::LibraryLoader::GetModuleHandleW,
                UI::WindowsAndMessaging::{
                    CreateWindowExW, RegisterClassExW, WNDCLASSEXW, WS_EX_NOACTIVATE,
                    WS_EX_TOOLWINDOW, WS_POPUP,
                },
            },
        };
        use windows_strings::w;

        const CLASS_NAME: windows::core::PCWSTR = w!("BandMixSmtcHiddenWindow");

        unsafe {
            let instance = HINSTANCE::from(GetModuleHandleW(None)?);

            let class = WNDCLASSEXW {
                cbSize: mem::size_of::<WNDCLASSEXW>() as u32,
                hInstance: instance,
                lpszClassName: CLASS_NAME,
                lpfnWndProc: Some(window_proc),
                ..Default::default()
            };

            if RegisterClassExW(&class) == 0 {
                return Err(Error::from_thread().into());
            }

            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                CLASS_NAME,
                w!("BandMix"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )?;

            Ok(Self(hwnd))
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for HiddenSmtcWindow {
    fn drop(&mut self) {
        use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;

        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

#[cfg(target_os = "windows")]
extern "system" fn window_proc(
    hwnd: windows::Win32::Foundation::HWND,
    message: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::DefWindowProcW;

    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

#[cfg(target_os = "windows")]
fn pump_windows_messages() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE, WM_QUIT,
    };

    unsafe {
        let mut message = MSG::default();

        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            if message.message == WM_QUIT {
                return false;
            }

            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }

    true
}
