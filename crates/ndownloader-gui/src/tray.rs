//! Cross-platform System Tray integration and single-instance advisory lock.

use crate::ui::ARROW;
use gpui_kit::Window;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// Fixed total budget for Windows OS logoff/shutdown saves (`WM_QUERYENDSESSION`),
/// staying safely inside Windows's ~30 s shutdown-block grace period.
pub const WINDOWS_OS_SHUTDOWN_BUDGET: Duration = Duration::from_secs(20);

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

/// Hooks `WM_QUERYENDSESSION` and `WM_ENDSESSION` on Windows so logoff/shutdown
/// while hidden in the tray registers `ShutdownBlockReasonCreate` on the live
/// `HWND` and saves state before GPUI's platform window exits on `WM_ENDSESSION`.
/// If the user cancels Windows shutdown (`WM_ENDSESSION` with `wParam == 0`),
/// `on_end_session_canceled` restores normal operation.
#[cfg(windows)]
pub fn install_windows_shutdown_hook(
    window: &Window,
    on_query_end_session: Arc<dyn Fn() + Send + Sync>,
    on_end_session_canceled: Arc<dyn Fn() + Send + Sync>,
) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    if let Ok(handle) = HasWindowHandle::window_handle(window)
        && let RawWindowHandle::Win32(win32) = handle.as_raw()
    {
        return unsafe {
            win_shutdown::install_for_hwnd(
                win32.hwnd.get() as _,
                on_query_end_session,
                on_end_session_canceled,
            )
        };
    }
    false
}

#[cfg(not(windows))]
pub fn install_windows_shutdown_hook(
    _window: &Window,
    _on_query_end_session: Arc<dyn Fn() + Send + Sync>,
    _on_end_session_canceled: Arc<dyn Fn() + Send + Sync>,
) -> bool {
    false
}

#[cfg(windows)]
mod win_shutdown {
    use std::sync::Arc;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::Shutdown::{
        ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy,
    };
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        WM_DESTROY, WM_ENDSESSION, WM_QUERYENDSESSION,
    };

    const SUBCLASS_ID: usize = 0x4E44_5348; // "NDSH"
    pub(super) const BLOCK_REASON: &str = "Saving downloads...";

    struct HookState {
        on_query_end_session: Arc<dyn Fn() + Send + Sync>,
        on_end_session_canceled: Arc<dyn Fn() + Send + Sync>,
    }

    pub(super) unsafe fn install_for_hwnd(
        hwnd: HWND,
        on_query_end_session: Arc<dyn Fn() + Send + Sync>,
        on_end_session_canceled: Arc<dyn Fn() + Send + Sync>,
    ) -> bool {
        let state = Box::into_raw(Box::new(HookState {
            on_query_end_session,
            on_end_session_canceled,
        }));
        let ok = unsafe {
            SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, state as usize) != 0
        };
        if !ok {
            unsafe { drop(Box::from_raw(state)) };
        }
        ok
    }

    unsafe extern "system" fn subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        uid_subclass: usize,
        dw_ref_data: usize,
    ) -> LRESULT {
        match msg {
            WM_QUERYENDSESSION => {
                let reason: Vec<u16> = BLOCK_REASON
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                // Register immediately inside WM_QUERYENDSESSION so Windows grants
                // the extended (~30 s) shutdown window even when hidden in the tray.
                let created = unsafe { ShutdownBlockReasonCreate(hwnd, reason.as_ptr()) != 0 };
                if dw_ref_data != 0 {
                    let state = unsafe { &*(dw_ref_data as *const HookState) };
                    (state.on_query_end_session)();
                }
                if created {
                    unsafe { ShutdownBlockReasonDestroy(hwnd) };
                }
                1
            }
            WM_ENDSESSION => {
                if wparam == 0 && dw_ref_data != 0 {
                    let state = unsafe { &*(dw_ref_data as *const HookState) };
                    (state.on_end_session_canceled)();
                }
                unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
            }
            WM_DESTROY => {
                unsafe { RemoveWindowSubclass(hwnd, Some(subclass_proc), uid_subclass) };
                if dw_ref_data != 0 {
                    unsafe { drop(Box::from_raw(dw_ref_data as *mut HookState)) };
                }
                unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
            }
            _ => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
        }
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

    #[cfg(windows)]
    fn query_shutdown_block_reason(hwnd: windows_sys::Win32::Foundation::HWND) -> Option<String> {
        use windows_sys::Win32::System::Shutdown::ShutdownBlockReasonQuery;

        let mut len = 0u32;
        if unsafe { ShutdownBlockReasonQuery(hwnd, std::ptr::null_mut(), &mut len) } == 0
            || len == 0
        {
            return None;
        }
        let mut buf = vec![0u16; len as usize];
        if unsafe { ShutdownBlockReasonQuery(hwnd, buf.as_mut_ptr(), &mut len) } == 0 {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]))
    }

    #[cfg(windows)]
    #[test]
    fn windows_shutdown_hook_blocks_and_saves_while_hidden_in_tray() {
        use super::win_shutdown;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::{Duration, Instant};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CW_USEDEFAULT, CreateWindowExW, DestroyWindow, IsWindow, IsWindowVisible, SW_HIDE,
            SendMessageW, ShowWindow, WM_ENDSESSION, WM_QUERYENDSESSION, WS_OVERLAPPEDWINDOW,
        };

        struct DropProbe(Arc<AtomicBool>);
        impl Drop for DropProbe {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let class_name: Vec<u16> = "STATIC".encode_utf16().chain(std::iter::once(0)).collect();
        let title: Vec<u16> = "ndownloader-shutdown-test"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                320,
                200,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!hwnd.is_null(), "CreateWindowExW failed");

        // Hide the top-level window just as hide_to_tray() does.
        unsafe { ShowWindow(hwnd, SW_HIDE) };
        assert_eq!(unsafe { IsWindowVisible(hwnd) }, 0, "window must be hidden");
        assert_ne!(unsafe { IsWindow(hwnd) }, 0, "window must be live");

        let save_count = Arc::new(AtomicUsize::new(0));
        let cancel_count = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let observed_hidden = Arc::new(AtomicBool::new(false));
        let observed_live = Arc::new(AtomicBool::new(false));
        let observed_reason = Arc::new(std::sync::Mutex::new(None::<String>));

        let save_cb = Arc::clone(&save_count);
        let cancel_cb = Arc::clone(&cancel_count);
        let hidden_cb = Arc::clone(&observed_hidden);
        let live_cb = Arc::clone(&observed_live);
        let reason_cb = Arc::clone(&observed_reason);
        let probe = DropProbe(Arc::clone(&dropped));
        let hwnd_raw = hwnd as usize;

        let on_end_session: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _keep_probe = &probe;
            let h = hwnd_raw as windows_sys::Win32::Foundation::HWND;
            hidden_cb.store(unsafe { IsWindowVisible(h) } == 0, Ordering::SeqCst);
            live_cb.store(unsafe { IsWindow(h) } != 0, Ordering::SeqCst);
            *reason_cb.lock().unwrap() = query_shutdown_block_reason(h);
            std::thread::sleep(Duration::from_millis(50));
            save_cb.fetch_add(1, Ordering::SeqCst);
        });
        let on_canceled: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            cancel_cb.fetch_add(1, Ordering::SeqCst);
        });
        let installed =
            unsafe { win_shutdown::install_for_hwnd(hwnd, on_end_session, on_canceled) };
        assert!(installed, "SetWindowSubclass failed");

        let t0 = Instant::now();
        let ret = unsafe { SendMessageW(hwnd, WM_QUERYENDSESSION, 0, 0) };
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(ret, 1, "WM_QUERYENDSESSION must return TRUE after saving");
        assert_eq!(save_count.load(Ordering::SeqCst), 1);
        assert!(
            observed_hidden.load(Ordering::SeqCst),
            "window must stay hidden in tray during shutdown save"
        );
        assert!(
            observed_live.load(Ordering::SeqCst),
            "window must remain live while saving"
        );
        assert_eq!(
            observed_reason.lock().unwrap().as_deref(),
            Some(win_shutdown::BLOCK_REASON),
            "ShutdownBlockReasonCreate must be active while saving"
        );
        assert_eq!(
            query_shutdown_block_reason(hwnd),
            None,
            "ShutdownBlockReasonDestroy must clear reason after saving"
        );

        // Simulate cancelled Windows shutdown (WM_ENDSESSION with wParam = 0):
        // must invoke the recovery callback, whereas wParam = 1 must not.
        unsafe { SendMessageW(hwnd, WM_ENDSESSION, 0, 0) };
        assert_eq!(cancel_count.load(Ordering::SeqCst), 1);
        let ret2 = unsafe { SendMessageW(hwnd, WM_QUERYENDSESSION, 0, 0) };
        assert_eq!(ret2, 1);
        assert_eq!(save_count.load(Ordering::SeqCst), 2);
        unsafe { SendMessageW(hwnd, WM_ENDSESSION, 1, 0) };
        assert_eq!(cancel_count.load(Ordering::SeqCst), 1);

        println!(
            "windows_tray_shutdown_win32_proof: hidden=true live=true reason=\"{}\" save_ms={:.1} cancel_recoveries=1",
            win_shutdown::BLOCK_REASON,
            elapsed_ms
        );

        unsafe { DestroyWindow(hwnd) };
        assert!(
            dropped.load(Ordering::SeqCst),
            "WM_DESTROY must clean up subclass state without leaking"
        );
    }

    /// Runs against a real GPUI window hidden to the tray on Windows (`--ignored --test-threads=1`).
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn windows_gpui_live_window_tray_shutdown_proof() {
        use super::{install_windows_shutdown_hook, win_shutdown};
        use gpui_kit::{AppContext as _, TaskExt as _, WindowOptions};
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IsWindow, IsWindowVisible, SW_HIDE, SendMessageW, ShowWindow, WM_QUERYENDSESSION,
        };

        let saved = Arc::new(AtomicBool::new(false));
        let observed_hidden = Arc::new(AtomicBool::new(false));
        let observed_live = Arc::new(AtomicBool::new(false));
        let observed_reason = Arc::new(std::sync::Mutex::new(None::<String>));
        let elapsed_ms_out = Arc::new(std::sync::Mutex::new(0.0f64));

        let saved_app = Arc::clone(&saved);
        let hidden_app = Arc::clone(&observed_hidden);
        let live_app = Arc::clone(&observed_live);
        let reason_app = Arc::clone(&observed_reason);
        let elapsed_app = Arc::clone(&elapsed_ms_out);

        gpui_kit::application().run(move |cx| {
            gpui_kit::init(cx);
            gpui_kit::open_window(WindowOptions::default(), cx, move |window, cx| {
                let raw_hwnd = match HasWindowHandle::window_handle(window)
                    .expect("GPUI window handle")
                    .as_raw()
                {
                    RawWindowHandle::Win32(h) => h.hwnd.get() as usize,
                    other => panic!("expected Win32 window handle, got {other:?}"),
                };

                let saved_cb = Arc::clone(&saved_app);
                let hidden_cb = Arc::clone(&hidden_app);
                let live_cb = Arc::clone(&live_app);
                let reason_cb = Arc::clone(&reason_app);
                assert!(
                    install_windows_shutdown_hook(
                        window,
                        Arc::new(move || {
                            let h = raw_hwnd as windows_sys::Win32::Foundation::HWND;
                            hidden_cb.store(unsafe { IsWindowVisible(h) } == 0, Ordering::SeqCst);
                            live_cb.store(unsafe { IsWindow(h) } != 0, Ordering::SeqCst);
                            *reason_cb.lock().unwrap() = query_shutdown_block_reason(h);
                            std::thread::sleep(Duration::from_millis(50));
                            saved_cb.store(true, Ordering::SeqCst);
                        }),
                        Arc::new(|| {}),
                    ),
                    "failed to install shutdown hook on live GPUI window"
                );

                // Hide the live GPUI window to the tray synchronously so it is
                // unambiguously hidden before dispatching WM_QUERYENDSESSION.
                let hwnd = raw_hwnd as windows_sys::Win32::Foundation::HWND;
                unsafe { ShowWindow(hwnd, SW_HIDE) };
                let t0 = Instant::now();
                let ret = unsafe { SendMessageW(hwnd, WM_QUERYENDSESSION, 0, 0) };
                *elapsed_app.lock().unwrap() = t0.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(ret, 1, "GPUI window WM_QUERYENDSESSION must return TRUE");
                assert_eq!(
                    query_shutdown_block_reason(hwnd),
                    None,
                    "shutdown block reason must be destroyed after save"
                );
                cx.defer(|cx| cx.quit());
                cx.new(|_| EmptyView)
            })
            .detach_and_log_err(cx);
        });

        assert!(saved.load(Ordering::SeqCst));
        assert!(observed_hidden.load(Ordering::SeqCst));
        assert!(observed_live.load(Ordering::SeqCst));
        assert_eq!(
            observed_reason.lock().unwrap().as_deref(),
            Some(win_shutdown::BLOCK_REASON)
        );
        println!(
            "windows_gpui_live_window_tray_shutdown_proof: hidden=true live=true reason=\"{}\" save_ms={:.1}",
            win_shutdown::BLOCK_REASON,
            *elapsed_ms_out.lock().unwrap()
        );
    }

    #[cfg(windows)]
    struct EmptyView;

    #[cfg(windows)]
    impl gpui_kit::Render for EmptyView {
        fn render(
            &mut self,
            _window: &mut gpui_kit::Window,
            _cx: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            gpui_kit::div()
        }
    }
}
