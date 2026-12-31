//! The icon of the window and the taskbar, in a version for light and one
//! for dark mode. macOS switches the icon of the app bundle by itself.

use egui::Context;

/// What is shown at the moment.
#[derive(Default)]
pub struct AppIcon {
    /// Dark mode of the title bar and of the taskbar.
    shown: Option<(bool, bool)>,
    /// When the taskbar's mode was last asked for, in seconds.
    #[cfg(windows)]
    asked: f64,
}

impl AppIcon {
    /// Follow the system's light or dark mode. Call once per frame.
    #[cfg(windows)]
    pub fn update(&mut self, ctx: &Context) {
        let window = ctx.system_theme() == Some(egui::Theme::Dark);
        let now = ctx.input(|i| i.time);
        // The taskbar has a mode of its own, which nothing announces.
        if self.shown.is_some_and(|s| s.0 == window) && now - self.asked < 2.0 {
            return;
        }
        self.asked = now;
        let wanted = (window, win::taskbar_is_dark().unwrap_or(window));
        if self.shown != Some(wanted) && win::set(wanted.0, wanted.1) {
            self.shown = Some(wanted);
        }
    }

    #[cfg(target_os = "macos")]
    pub fn update(&mut self, _: &Context) {
        self.shown = None;
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    pub fn update(&mut self, ctx: &Context) {
        let dark = ctx.system_theme() == Some(egui::Theme::Dark);
        // The window starts with the light one.
        if self.shown.unwrap_or_default().0 != dark {
            ctx.send_viewport_cmd(egui::ViewportCommand::Icon(crate::assets::window_icon(dark).map(std::sync::Arc::new)));
            self.shown = Some((dark, dark));
        }
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;

    const LIGHT: &[u8] = include_bytes!("../../../packaging/windows/sqlvanta.ico");
    const DARK: &[u8] = include_bytes!("../../../packaging/windows/sqlvanta-dark.ico");

    #[link(name = "user32")]
    extern "system" {
        fn GetActiveWindow() -> *mut c_void;
        fn GetSystemMetrics(index: i32) -> i32;
        fn CreateIconFromResourceEx(bits: *const u8, size: u32, icon: i32, version: u32, w: i32, h: i32, flags: u32) -> *mut c_void;
        fn SendMessageW(window: *mut c_void, message: u32, w: usize, l: isize) -> isize;
        fn DestroyIcon(icon: *mut c_void) -> i32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(
            key: isize,
            sub_key: *const u16,
            value: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut c_void,
            size: *mut u32,
        ) -> i32;
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    pub fn taskbar_is_dark() -> Option<bool> {
        const CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;
        const DWORD: u32 = 0x10;
        let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
        let name = wide("SystemUsesLightTheme");
        let (mut light, mut size) = (0u32, 4u32);
        // SAFETY: both texts end with a zero, and `size` is that of `light`.
        let status = unsafe {
            let data = (&raw mut light).cast();
            RegGetValueW(CURRENT_USER, key.as_ptr(), name.as_ptr(), DWORD, std::ptr::null_mut(), data, &mut size)
        };
        (status == 0).then_some(light == 0)
    }

    /// The picture of an .ico file that suits `size` best: the next larger one.
    pub fn picture(ico: &[u8], size: i32) -> Option<&[u8]> {
        let count = u16::from_le_bytes(ico.get(4..6)?.try_into().ok()?) as usize;
        let entries = ico.get(6..6 + 16 * count)?.chunks(16);
        let side = |e: &[u8]| if e[0] == 0 { 256 } else { i32::from(e[0]) };
        let best = entries.clone().filter(|e| side(e) >= size).min_by_key(|e| side(e)).or_else(|| entries.max_by_key(|e| side(e)))?;
        let number = |at: usize| Some(u32::from_le_bytes(best.get(at..at + 4)?.try_into().ok()?) as usize);
        let (length, start) = (number(8)?, number(12)?);
        ico.get(start..start.checked_add(length)?)
    }

    /// Set the small icon (title bar) and the big one (taskbar, Alt+Tab).
    /// False while the window is not there or not in front yet.
    pub fn set(window_dark: bool, taskbar_dark: bool) -> bool {
        const SET_ICON: u32 = 0x80;
        // SAFETY: no arguments; the window belongs to this thread, or is null.
        let window = unsafe { GetActiveWindow() };
        if window.is_null() {
            return false;
        }
        // (which icon, metric of its size, dark)
        for (which, metric, dark) in [(0, 49, window_dark), (1, 11, taskbar_dark)] {
            // SAFETY: a number in, a number out.
            let size = unsafe { GetSystemMetrics(metric) };
            let Some(png) = picture(if dark { DARK } else { LIGHT }, size) else { continue };
            // SAFETY: the picture is only read, for as long as the call lasts.
            // An icon the window had before was made here or by eframe, and
            // nothing else uses it.
            unsafe {
                let icon = CreateIconFromResourceEx(png.as_ptr(), png.len() as u32, 1, 0x0003_0000, size, size, 0);
                if !icon.is_null() {
                    let before = SendMessageW(window, SET_ICON, which, icon as isize);
                    if before != 0 {
                        DestroyIcon(before as *mut c_void);
                    }
                }
            }
        }
        true
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn pictures_by_size() {
            let side = |png: &[u8]| u32::from_be_bytes(png[16..20].try_into().unwrap());
            for ico in [super::LIGHT, super::DARK] {
                for (asked, got) in [(16, 16), (20, 24), (32, 32), (40, 48), (300, 256)] {
                    assert_eq!(side(super::picture(ico, asked).unwrap()), got);
                }
            }
            assert!(super::picture(&[0; 6], 16).is_none() && super::picture(&[1], 16).is_none());
        }
    }
}
