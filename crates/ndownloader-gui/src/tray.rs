//! Cross-platform System Tray integration and single-instance advisory lock.

use crate::ui::ARROW;
use gpui_kit::Window;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// Actions forwarded from the OS system tray into `AppShell`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayAction {
    Show,
    PauseAll,
    ResumeAll,
    Quit,
}

/// Holds the active OS tray icon handle alive for the lifetime of the app.
pub struct TrayHandle {
    _icon: TrayIcon,
    rx: Receiver<TrayAction>,
}

impl TrayHandle {
    /// Tries to create a system tray icon (`ksni` D-Bus on Linux, Win32 on Windows).
    ///
    /// Returns `None` if building the icon fails (for example, no D-Bus session).
    /// Note that on Linux (`ksni`), `build()` can still succeed even when the
    /// desktop environment has no visible tray host, so the UI also keeps an
    /// always-visible Quit button.
    pub fn try_spawn() -> Option<Self> {
        let icon = build_rgba_icon()?;
        let menu = Menu::new();
        let show = MenuItem::new("Show ndownloader", true, None);
        let pause_all = MenuItem::new("Pause All", true, None);
        let resume_all = MenuItem::new("Resume All", true, None);
        let quit = MenuItem::new("Quit", true, None);

        let show_id = show.id().clone();
        let pause_id = pause_all.id().clone();
        let resume_id = resume_all.id().clone();
        let quit_id = quit.id().clone();

        menu.append(&show).ok()?;
        menu.append(&PredefinedMenuItem::separator()).ok()?;
        menu.append(&pause_all).ok()?;
        menu.append(&resume_all).ok()?;
        menu.append(&PredefinedMenuItem::separator()).ok()?;
        menu.append(&quit).ok()?;

        let tray = TrayIconBuilder::new()
            .with_tooltip("ndownloader")
            .with_icon(icon)
            .with_menu(Box::new(menu))
            .build()
            .ok()?;

        let (tx, rx) = mpsc::channel();
        spawn_event_forwarders(tx, show_id, pause_id, resume_id, quit_id);
        Some(Self { _icon: tray, rx })
    }

    pub fn drain_actions(&self) -> Vec<TrayAction> {
        let mut out = Vec::new();
        while let Ok(action) = self.rx.try_recv() {
            out.push(action);
        }
        out
    }
}

/// Leaves only the tray icon. GPUI can't hide a window, so other systems minimize it.
pub fn hide_to_tray(window: &Window) {
    #[cfg(windows)]
    set_window_shown(window, false);
    #[cfg(not(windows))]
    window.minimize_window();
}

pub fn show_from_tray(window: &Window) {
    #[cfg(windows)]
    set_window_shown(window, true);
    window.activate_window();
}

#[cfg(windows)]
fn set_window_shown(window: &Window, shown: bool) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOW, ShowWindowAsync};

    if let Ok(handle) = HasWindowHandle::window_handle(window)
        && let RawWindowHandle::Win32(handle) = handle.as_raw()
    {
        let command = if shown { SW_SHOW } else { SW_HIDE };
        // Async, since GPUI may be in the middle of a message for this window.
        unsafe { ShowWindowAsync(handle.hwnd.get() as _, command) };
    }
}

fn spawn_event_forwarders(
    tx: mpsc::Sender<TrayAction>,
    show_id: MenuId,
    pause_id: MenuId,
    resume_id: MenuId,
    quit_id: MenuId,
) {
    let tx_menu = tx.clone();
    std::thread::spawn(move || {
        let menu_rx = MenuEvent::receiver();
        while let Ok(ev) = menu_rx.recv() {
            let action = if ev.id == show_id {
                Some(TrayAction::Show)
            } else if ev.id == pause_id {
                Some(TrayAction::PauseAll)
            } else if ev.id == resume_id {
                Some(TrayAction::ResumeAll)
            } else if ev.id == quit_id {
                Some(TrayAction::Quit)
            } else {
                None
            };
            if let Some(a) = action
                && tx_menu.send(a).is_err()
            {
                break;
            }
        }
    });

    std::thread::spawn(move || {
        let icon_rx = TrayIconEvent::receiver();
        while let Ok(ev) = icon_rx.recv() {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = ev
                && tx.send(TrayAction::Show).is_err()
            {
                break;
            }
        }
    });
}

/// Draws the app's arrow mark in memory so no icon file is needed at runtime.
fn build_rgba_icon() -> Option<Icon> {
    const PITCH: usize = 6;
    const CELL: usize = PITCH - 1;
    const SIZE: usize = 32;
    // Five cells and four gaps are 29 pixels, so centre them in 32.
    const EDGE: usize = 1;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];

    for (row, line) in ARROW.iter().enumerate() {
        for (col, _) in line.iter().enumerate().filter(|(_, c)| **c == b'#') {
            for y in 0..CELL {
                for x in 0..CELL {
                    let idx = ((EDGE + row * PITCH + y) * SIZE + EDGE + col * PITCH + x) * 4;
                    rgba[idx..idx + 4].copy_from_slice(&[0xf2, 0xa9, 0x3b, 0xff]);
                }
            }
        }
    }

    Icon::from_rgba(rgba, SIZE as u32, SIZE as u32).ok()
}

/// Advisory file lock ensuring only one `ndownloader-gui` instance accesses the
/// SQLite queue and `.ndpart` files at a time.
pub struct SingleInstanceLock {
    _file: File,
}

impl SingleInstanceLock {
    /// Tries to acquire an exclusive lock at `lock_path`.
    /// Returns `Ok(None)` if another running instance already holds the lock.
    pub fn try_acquire(lock_path: &Path) -> std::io::Result<Option<Self>> {
        if let Some(parent) = lock_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;

        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SingleInstanceLock;

    #[test]
    fn single_instance_lock_blocks_second_holder_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("ndownloader.lock");

        let first = SingleInstanceLock::try_acquire(&lock_path)
            .unwrap()
            .expect("first lock should succeed");
        assert!(
            SingleInstanceLock::try_acquire(&lock_path)
                .unwrap()
                .is_none(),
            "second lock should be rejected while first is alive"
        );

        drop(first);
        assert!(
            SingleInstanceLock::try_acquire(&lock_path)
                .unwrap()
                .is_some(),
            "lock should be re-acquirable after drop"
        );
    }
}
