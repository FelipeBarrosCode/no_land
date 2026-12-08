#[cfg(target_os = "macos")]
use std::ffi::c_void;
use std::sync::{
    atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering},
    mpsc, Arc, OnceLock, Weak,
};

#[cfg(target_os = "linux")]
use gtk::{gdk, glib, prelude::*};
#[cfg(target_os = "macos")]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tauri::{Runtime, Window};

#[cfg(not(target_os = "macos"))]
use crate::moonlight::native;
use crate::{
    input::{
        event::{ButtonState, MouseButton},
        manager::InputManager,
        state::MouseMode,
    },
    moonlight::domain::MoonlightError,
};

static INPUT_MANAGER: OnceLock<Weak<InputManager>> = OnceLock::new();
#[cfg(target_os = "linux")]
static LINUX_INPUT_OWNER: OnceLock<std::thread::ThreadId> = OnceLock::new();
#[cfg(target_os = "linux")]
static LINUX_INPUT_GENERATION: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static LINUX_INSTALLED_GENERATION: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static LINUX_PUMP_QUEUED: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "linux")]
struct LinuxGtkKeyHandlers {
    window: gtk::ApplicationWindow,
    press: glib::SignalHandlerId,
    release: glib::SignalHandlerId,
}

#[cfg(target_os = "linux")]
thread_local! {
    static LINUX_GTK_KEY_HANDLERS: std::cell::RefCell<Option<LinuxGtkKeyHandlers>> =
        const { std::cell::RefCell::new(None) };
}

// The existing native bindings are handwritten in build.rs. Keep these
// Linux-only additions here rather than changing the cross-platform bindings.
#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn nl_desktop_input_pump();
    fn nl_desktop_input_notify_focus(focused: bool);
    fn nl_desktop_input_gtk_key(
        hardware_code: u16,
        virtual_key: u16,
        pressed: bool,
        modifiers: u8,
    ) -> bool;
}
static DEBUG_CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);
static DEBUG_CAPTURE_MODE: AtomicI32 = AtomicI32::new(0);
static DEBUG_CAPTURE_REQUESTS: AtomicU64 = AtomicU64::new(0);
static DEBUG_NATIVE_MOUSE_MOVES: AtomicU64 = AtomicU64::new(0);
static DEBUG_NATIVE_MOUSE_DOWNS: AtomicU64 = AtomicU64::new(0);
static DEBUG_NATIVE_MOUSE_UPS: AtomicU64 = AtomicU64::new(0);
static DEBUG_NATIVE_KEYS: AtomicU64 = AtomicU64::new(0);
static DEBUG_RUST_RELATIVE_CALLBACKS: AtomicU64 = AtomicU64::new(0);
static DEBUG_RUST_ABSOLUTE_CALLBACKS: AtomicU64 = AtomicU64::new(0);
static DEBUG_RUST_BUTTON_CALLBACKS: AtomicU64 = AtomicU64::new(0);
static DEBUG_RUST_KEY_CALLBACKS: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn noland_macos_resolve_stream_target_view(ns_view: *mut c_void) -> *mut c_void;
    fn noland_macos_input_install(ns_view: *mut c_void) -> i32;
    fn noland_macos_input_uninstall(ns_view: *mut c_void);
    fn noland_macos_input_set_capture_active(ns_view: *mut c_void, active: bool, mode: i32) -> i32;
    fn noland_macos_input_set_debug_overlay_enabled(enabled: bool);
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopInputDebugSnapshot {
    pub capture_active: bool,
    pub capture_mode: i32,
    pub capture_requests: u64,
    pub native_mouse_moves: u64,
    pub native_mouse_downs: u64,
    pub native_mouse_ups: u64,
    pub native_keys: u64,
    pub rust_relative_callbacks: u64,
    pub rust_absolute_callbacks: u64,
    pub rust_button_callbacks: u64,
    pub rust_key_callbacks: u64,
}

pub fn desktop_input_debug_snapshot() -> DesktopInputDebugSnapshot {
    DesktopInputDebugSnapshot {
        capture_active: DEBUG_CAPTURE_ACTIVE.load(Ordering::Relaxed),
        capture_mode: DEBUG_CAPTURE_MODE.load(Ordering::Relaxed),
        capture_requests: DEBUG_CAPTURE_REQUESTS.load(Ordering::Relaxed),
        native_mouse_moves: DEBUG_NATIVE_MOUSE_MOVES.load(Ordering::Relaxed),
        native_mouse_downs: DEBUG_NATIVE_MOUSE_DOWNS.load(Ordering::Relaxed),
        native_mouse_ups: DEBUG_NATIVE_MOUSE_UPS.load(Ordering::Relaxed),
        native_keys: DEBUG_NATIVE_KEYS.load(Ordering::Relaxed),
        rust_relative_callbacks: DEBUG_RUST_RELATIVE_CALLBACKS.load(Ordering::Relaxed),
        rust_absolute_callbacks: DEBUG_RUST_ABSOLUTE_CALLBACKS.load(Ordering::Relaxed),
        rust_button_callbacks: DEBUG_RUST_BUTTON_CALLBACKS.load(Ordering::Relaxed),
        rust_key_callbacks: DEBUG_RUST_KEY_CALLBACKS.load(Ordering::Relaxed),
    }
}

// Aggregate ingress is counted before native filtering/discard, unlike the
// existing callback totals. Never include key values, text, or coordinates.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub extern "C" fn noland_desktop_input_log_delivery(
    keys: u32,
    motion: u32,
    other_window: u32,
    boundary_batches: u32,
    mouse_focus_losses: u32,
    focused: bool,
    captured: bool,
    mouse_focused: bool,
) {
    let manager = INPUT_MANAGER.get().and_then(Weak::upgrade);
    let state = manager.as_ref().map(|manager| manager.capture_state());
    let callbacks = desktop_input_debug_snapshot();
    let worker = crate::input::worker::input_worker_debug_snapshot();
    tracing::info!(
        keys,
        motion,
        other_window,
        boundary_batches,
        mouse_focus_losses,
        focused,
        captured,
        mouse_focused,
        manager_active = state.as_ref().is_some_and(|state| state.active),
        manager_focused = state.as_ref().is_some_and(|state| state.focused),
        key_callbacks_total = callbacks.rust_key_callbacks,
        motion_callbacks_total = callbacks.rust_relative_callbacks,
        key_sends_total = worker.key_send_attempts,
        motion_sends_total = worker.relative_send_attempts,
        send_errors_total = worker.send_errors,
        "Linux input: 5s ingress and cumulative delivery counters"
    );
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_debug_capture_active() -> bool {
    DEBUG_CAPTURE_ACTIVE.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_debug_capture_mode() -> i32 {
    DEBUG_CAPTURE_MODE.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_debug_capture_requests() -> u64 {
    DEBUG_CAPTURE_REQUESTS.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_debug_native_mouse_moves() -> u64 {
    DEBUG_NATIVE_MOUSE_MOVES.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_debug_native_mouse_downs() -> u64 {
    DEBUG_NATIVE_MOUSE_DOWNS.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_debug_native_mouse_ups() -> u64 {
    DEBUG_NATIVE_MOUSE_UPS.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_debug_native_keys() -> u64 {
    DEBUG_NATIVE_KEYS.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_debug_rust_relative_callbacks() -> u64 {
    DEBUG_RUST_RELATIVE_CALLBACKS.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_debug_rust_absolute_callbacks() -> u64 {
    DEBUG_RUST_ABSOLUTE_CALLBACKS.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_debug_rust_button_callbacks() -> u64 {
    DEBUG_RUST_BUTTON_CALLBACKS.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_debug_rust_key_callbacks() -> u64 {
    DEBUG_RUST_KEY_CALLBACKS.load(Ordering::Relaxed)
}

pub fn set_native_stream_input_debug_overlay_enabled(enabled: bool) {
    #[cfg(target_os = "macos")]
    unsafe {
        noland_macos_input_set_debug_overlay_enabled(enabled);
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = enabled;
    }
}

#[cfg(target_os = "linux")]
fn linux_hardware_virtual_key(code: u16) -> u16 {
    // Physical positions for standard Xorg/XWayland evdev keycodes, not custom XKB maps.
    match code {
        9 => 0x1B,
        10..=18 => 0x31 + (code - 10),
        19 => 0x30,
        20 => 0xBD,
        21 => 0xBB,
        22 => 0x08,
        23 => 0x09,
        24..=33 => b"QWERTYUIOP"[(code - 24) as usize] as u16,
        34 => 0xDB,
        35 => 0xDD,
        36 | 104 => 0x0D,
        37 => 0xA2,
        38..=46 => b"ASDFGHJKL"[(code - 38) as usize] as u16,
        47 => 0xBA,
        48 => 0xDE,
        49 => 0xC0,
        50 => 0xA0,
        51 => 0xDC,
        52..=58 => b"ZXCVBNM"[(code - 52) as usize] as u16,
        59 => 0xBC,
        60 => 0xBE,
        61 => 0xBF,
        62 => 0xA1,
        63 => 0x6A,
        64 => 0xA4,
        65 => 0x20,
        66 => 0x14,
        67..=76 => 0x70 + (code - 67),
        77 => 0x90,
        78 => 0x91,
        79 => 0x67,
        80 => 0x68,
        81 => 0x69,
        82 => 0x6D,
        83 => 0x64,
        84 => 0x65,
        85 => 0x66,
        86 => 0x6B,
        87 => 0x61,
        88 => 0x62,
        89 => 0x63,
        90 => 0x60,
        91 => 0x6E,
        94 => 0xE2,
        95 => 0x7A,
        96 => 0x7B,
        105 => 0xA3,
        106 => 0x6F,
        107 => 0x2C,
        108 => 0xA5,
        110 => 0x24,
        111 => 0x26,
        112 => 0x21,
        113 => 0x25,
        114 => 0x27,
        115 => 0x23,
        116 => 0x28,
        117 => 0x22,
        118 => 0x2D,
        119 => 0x2E,
        127 => 0x13,
        129 => 0x6C,
        133 => 0x5B,
        134 => 0x5C,
        135 => 0x5D,
        191..=202 => 0x7C + (code - 191),
        _ => 0,
    }
}

#[cfg(target_os = "linux")]
fn forward_linux_gtk_key(
    event: &gdk::EventKey,
    pressed: bool,
    generation: u64,
) -> glib::Propagation {
    if LINUX_INPUT_GENERATION.load(Ordering::Acquire) != generation
        || LINUX_INSTALLED_GENERATION.load(Ordering::Acquire) != generation
    {
        return glib::Propagation::Proceed;
    }
    let state = event.state();
    let mut modifiers = 0;
    if state.contains(gdk::ModifierType::SHIFT_MASK) {
        modifiers |= 1;
    }
    if state.contains(gdk::ModifierType::CONTROL_MASK) {
        modifiers |= 2;
    }
    if state.contains(gdk::ModifierType::MOD1_MASK) {
        modifiers |= 4;
    }
    if state.intersects(
        gdk::ModifierType::MOD4_MASK | gdk::ModifierType::SUPER_MASK | gdk::ModifierType::META_MASK,
    ) {
        modifiers |= 8;
    }
    let hardware_code = event.hardware_keycode();
    if unsafe {
        nl_desktop_input_gtk_key(
            hardware_code,
            linux_hardware_virtual_key(hardware_code),
            pressed,
            modifiers,
        )
    } {
        glib::Propagation::Stop
    } else {
        glib::Propagation::Proceed
    }
}

#[cfg(target_os = "linux")]
fn uninstall_linux_gtk_keys() {
    let handlers = LINUX_GTK_KEY_HANDLERS.with(|slot| slot.borrow_mut().take());
    if let Some(handlers) = handlers {
        handlers.window.disconnect(handlers.press);
        handlers.window.disconnect(handlers.release);
    }
}

#[cfg(target_os = "linux")]
fn install_linux_gtk_keys<R: Runtime>(
    window: &Window<R>,
    generation: u64,
) -> Result<(), MoonlightError> {
    let window = window.gtk_window().map_err(|error| {
        MoonlightError::Native(format!("failed to access GTK stream window: {error}"))
    })?;
    let press = window
        .connect_key_press_event(move |_, event| forward_linux_gtk_key(event, true, generation));
    let release = window
        .connect_key_release_event(move |_, event| forward_linux_gtk_key(event, false, generation));
    LINUX_GTK_KEY_HANDLERS.with(|slot| {
        *slot.borrow_mut() = Some(LinuxGtkKeyHandlers {
            window,
            press,
            release,
        });
    });
    Ok(())
}

#[cfg(target_os = "linux")]
fn start_linux_input_pump<R: Runtime>(
    window: &Window<R>,
    generation: u64,
) -> Result<(), MoonlightError> {
    if LINUX_INPUT_GENERATION.load(Ordering::Acquire) != generation {
        return Err(MoonlightError::Native(
            "Linux input install superseded".into(),
        ));
    }
    LINUX_INSTALLED_GENERATION.store(generation, Ordering::Release);
    let window = window.clone();
    let result = std::thread::Builder::new()
        .name("linux-input-pump".into())
        .spawn(move || {
            while LINUX_INSTALLED_GENERATION.load(Ordering::Acquire) == generation
                && LINUX_INPUT_GENERATION.load(Ordering::Acquire) == generation
            {
                std::thread::sleep(std::time::Duration::from_millis(8));
                if LINUX_INSTALLED_GENERATION.load(Ordering::Acquire) != generation
                    || LINUX_INPUT_GENERATION.load(Ordering::Acquire) != generation
                {
                    break;
                }
                if LINUX_PUMP_QUEUED
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    continue;
                }
                if let Err(error) = window.run_on_main_thread(move || {
                    if LINUX_INSTALLED_GENERATION.load(Ordering::Acquire) == generation
                        && LINUX_INPUT_GENERATION.load(Ordering::Acquire) == generation
                    {
                        unsafe { nl_desktop_input_pump() };
                    }
                    // Only the queued callback clears this flag, even across
                    // uninstall/reinstall, so old generations cannot add backlog.
                    LINUX_PUMP_QUEUED.store(false, Ordering::Release);
                }) {
                    LINUX_PUMP_QUEUED.store(false, Ordering::Release);
                    tracing::warn!(%error, "Linux input pump dispatch failed");
                    break;
                }
            }
        });
    if let Err(error) = result {
        LINUX_INSTALLED_GENERATION.store(0, Ordering::Release);
        return Err(MoonlightError::Native(format!(
            "failed to schedule Linux input pump: {error}"
        )));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn notify_native_stream_input_focus<R: Runtime>(
    window: &Window<R>,
    focused: bool,
) -> Result<(), MoonlightError> {
    let generation = LINUX_INPUT_GENERATION.load(Ordering::Acquire);
    run_on_window_main_thread(window, move |_| {
        if generation != 0
            && LINUX_INSTALLED_GENERATION.load(Ordering::Acquire) == generation
            && LINUX_INPUT_GENERATION.load(Ordering::Acquire) == generation
        {
            unsafe { nl_desktop_input_notify_focus(focused) };
        }
        Ok(())
    })
}

#[cfg(target_os = "linux")]
fn set_linux_capture<R: Runtime>(
    window: &Window<R>,
    active: bool,
    mode: i32,
) -> Result<bool, MoonlightError> {
    let generation = LINUX_INPUT_GENERATION.load(Ordering::Acquire);
    run_on_window_main_thread(window, move |_| {
        if LINUX_INPUT_GENERATION.load(Ordering::Acquire) != generation {
            return Ok(false);
        }
        if generation == 0 || LINUX_INSTALLED_GENERATION.load(Ordering::Acquire) != generation {
            noland_desktop_input_on_capture_changed(false, 0);
            return Ok(false);
        }
        match unsafe { native::nl_desktop_input_set_capture_active(active, mode) } {
            0 => Ok(true),
            1 => Ok(false), // Armed but unfocused, or waiting to drain a boundary batch.
            code => Err(MoonlightError::Native(format!(
                "failed to apply Linux native input capture: {code} (see SDL input log)"
            ))),
        }
    })
}

pub fn install_native_stream_input<R: Runtime>(
    window: &Window<R>,
    input: Arc<InputManager>,
) -> Result<(), MoonlightError> {
    let _ = INPUT_MANAGER.set(Arc::downgrade(&input));
    #[cfg(target_os = "linux")]
    let generation = LINUX_INPUT_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;

    #[cfg(target_os = "macos")]
    {
        run_on_window_main_thread(window, |window| {
            let view = appkit_view_ptr(window)?;
            let result = unsafe { noland_macos_input_install(view) };
            if result != 0 {
                return Err(MoonlightError::Native(format!(
                    "failed to install macOS native stream input bridge: {result}"
                )));
            }
            Ok(())
        })?;
    }

    #[cfg(not(target_os = "macos"))]
    {
        run_on_window_main_thread(window, move |window| {
            #[cfg(target_os = "linux")]
            {
                if LINUX_INPUT_GENERATION.load(Ordering::Acquire) != generation {
                    return Err(MoonlightError::Native(
                        "Linux input install superseded".into(),
                    ));
                }
                LINUX_INSTALLED_GENERATION.store(0, Ordering::Release);
                // A newer install can overtake a queued uninstall via the UI
                // fast path. Retire the old native instance here in that case.
                uninstall_linux_gtk_keys();
                unsafe { native::nl_desktop_input_uninstall() };
            }
            let surface = super::window::stream_window_surface_descriptor(window)?.to_native();
            if surface.surface_type == native::nl_surface_type_NL_SURFACE_WAYLAND_SURFACE {
                return Err(MoonlightError::Native(
                    "The SDL2 input bridge requires X11/XWayland. Restart No Land with GDK_BACKEND=x11 and SDL_VIDEODRIVER=x11.".into(),
                ));
            }
            let result = unsafe { native::nl_desktop_input_install(&surface) };
            if result != 0 {
                #[cfg(target_os = "linux")]
                unsafe {
                    native::nl_desktop_input_uninstall()
                };
                return Err(MoonlightError::Native(format!(
                    "failed to install native desktop stream input bridge: {result}"
                )));
            }
            #[cfg(target_os = "linux")]
            if let Err(error) = install_linux_gtk_keys(window, generation)
                .and_then(|()| start_linux_input_pump(window, generation))
            {
                LINUX_INSTALLED_GENERATION.store(0, Ordering::Release);
                uninstall_linux_gtk_keys();
                unsafe { native::nl_desktop_input_uninstall() };
                return Err(error);
            }
            Ok(())
        })?;
    }

    Ok(())
}

pub fn uninstall_native_stream_input<R: Runtime>(window: &Window<R>) -> Result<(), MoonlightError> {
    #[cfg(target_os = "macos")]
    {
        run_on_window_main_thread(window, |window| {
            let view = appkit_view_ptr(window)?;
            unsafe { noland_macos_input_uninstall(view) };
            Ok(())
        })?;
    }

    #[cfg(target_os = "linux")]
    {
        // Invalidate queued work at request time, including an install that
        // has not reached the UI thread yet.
        let generation = LINUX_INPUT_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
        run_on_window_main_thread(window, move |_| {
            if LINUX_INPUT_GENERATION.load(Ordering::Acquire) == generation {
                LINUX_INSTALLED_GENERATION.store(0, Ordering::Release);
                uninstall_linux_gtk_keys();
                unsafe { native::nl_desktop_input_uninstall() };
            }
            Ok(())
        })?;
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = window;
        unsafe { native::nl_desktop_input_uninstall() };
    }

    Ok(())
}

pub fn activate_native_stream_input<R: Runtime>(
    window: &Window<R>,
    mode: MouseMode,
) -> Result<bool, MoonlightError> {
    #[cfg(target_os = "macos")]
    {
        return run_on_window_main_thread(window, move |window| {
            let view = appkit_view_ptr(window)?;
            let result = unsafe {
                noland_macos_input_set_capture_active(view, true, native_capture_mode(mode))
            };
            match result {
                0 => Ok(true),
                1 => Ok(false),
                other => Err(MoonlightError::Native(format!(
                    "failed to activate macOS native stream input capture: {other}"
                ))),
            }
        });
    }

    #[cfg(target_os = "linux")]
    {
        return set_linux_capture(window, true, native_capture_mode(mode));
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = window;
        let result =
            unsafe { native::nl_desktop_input_set_capture_active(true, native_capture_mode(mode)) };
        match result {
            0 => Ok(true),
            1 => Ok(false),
            other => Err(MoonlightError::Native(format!(
                "failed to activate native desktop stream input capture: {other}"
            ))),
        }
    }
}

pub fn deactivate_native_stream_input<R: Runtime>(
    window: &Window<R>,
) -> Result<bool, MoonlightError> {
    #[cfg(target_os = "macos")]
    {
        return run_on_window_main_thread(window, |window| {
            let view = appkit_view_ptr(window)?;
            let result = unsafe { noland_macos_input_set_capture_active(view, false, 0) };
            match result {
                0 => Ok(true),
                1 => Ok(false),
                other => Err(MoonlightError::Native(format!(
                    "failed to deactivate macOS native stream input capture: {other}"
                ))),
            }
        });
    }

    #[cfg(target_os = "linux")]
    {
        return set_linux_capture(window, false, 0);
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = window;
        let result = unsafe { native::nl_desktop_input_set_capture_active(false, 0) };
        match result {
            0 => Ok(true),
            1 => Ok(false),
            other => Err(MoonlightError::Native(format!(
                "failed to deactivate native desktop stream input capture: {other}"
            ))),
        }
    }
}

#[cfg(target_os = "macos")]
fn appkit_view_ptr<R: Runtime>(window: &Window<R>) -> Result<*mut c_void, MoonlightError> {
    let raw_window = window
        .window_handle()
        .map_err(|error| MoonlightError::Native(error.to_string()))?
        .as_raw();
    match raw_window {
        RawWindowHandle::AppKit(handle) => {
            let resolved =
                unsafe { noland_macos_resolve_stream_target_view(handle.ns_view.as_ptr()) };
            Ok(if resolved.is_null() {
                handle.ns_view.as_ptr()
            } else {
                resolved
            })
        }
        other => Err(MoonlightError::Native(format!(
            "expected AppKit window handle for native stream input, got {other:?}"
        ))),
    }
}

fn native_capture_mode(mode: MouseMode) -> i32 {
    match mode {
        MouseMode::Relative => 1,
        MouseMode::Absolute => 2,
    }
}

fn run_on_window_main_thread<R, T, F>(window: &Window<R>, f: F) -> Result<T, MoonlightError>
where
    R: Runtime,
    T: Send + 'static,
    F: FnOnce(&Window<R>) -> Result<T, MoonlightError> + Send + 'static,
{
    #[cfg(target_os = "linux")]
    if LINUX_INPUT_OWNER.get() == Some(&std::thread::current().id()) {
        return f(window);
    }
    let window = window.clone();
    let main_thread_window = window.clone();
    // Wry 2.12.3 send_user_message executes Task inline on its main thread,
    // including the first call before we have recorded LINUX_INPUT_OWNER.
    // The buffered channel permits that inline send before recv below.
    let (tx, rx) = mpsc::sync_channel(1);
    window
        .run_on_main_thread(move || {
            #[cfg(target_os = "linux")]
            let _ = LINUX_INPUT_OWNER.set(std::thread::current().id());
            let result = f(&main_thread_window);
            let _ = tx.send(result);
        })
        .map_err(|error| MoonlightError::Native(error.to_string()))?;

    rx.recv().map_err(|error| {
        MoonlightError::Native(format!(
            "failed to receive main-thread input bridge result: {error}"
        ))
    })?
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_on_relative_mouse(delta_x: f64, delta_y: f64) {
    DEBUG_RUST_RELATIVE_CALLBACKS.fetch_add(1, Ordering::Relaxed);
    if let Some(manager) = INPUT_MANAGER.get().and_then(Weak::upgrade) {
        manager.relative_motion(delta_x.round() as i32, delta_y.round() as i32);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_on_absolute_mouse(
    x: f64,
    y: f64,
    content_width: f64,
    content_height: f64,
) {
    DEBUG_RUST_ABSOLUTE_CALLBACKS.fetch_add(1, Ordering::Relaxed);
    if let Some(manager) = INPUT_MANAGER.get().and_then(Weak::upgrade) {
        manager.absolute_motion_in_content(x, y, content_width, content_height);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_on_mouse_button(button: u8, pressed: bool) {
    DEBUG_RUST_BUTTON_CALLBACKS.fetch_add(1, Ordering::Relaxed);
    let Some(manager) = INPUT_MANAGER.get().and_then(Weak::upgrade) else {
        return;
    };
    let Some(button) = map_mouse_button(button) else {
        return;
    };
    manager.mouse_button(
        button,
        if pressed {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        },
    );
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_on_vertical_scroll(amount: f64, high_resolution: bool) {
    if let Some(manager) = INPUT_MANAGER.get().and_then(Weak::upgrade) {
        manager.vertical_scroll(amount.round() as i32, high_resolution);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_on_horizontal_scroll(amount: f64, high_resolution: bool) {
    if let Some(manager) = INPUT_MANAGER.get().and_then(Weak::upgrade) {
        manager.horizontal_scroll(amount.round() as i32, high_resolution);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_on_keyboard(virtual_key: u16, pressed: bool, modifiers: u8) {
    DEBUG_RUST_KEY_CALLBACKS.fetch_add(1, Ordering::Relaxed);
    if let Some(manager) = INPUT_MANAGER.get().and_then(Weak::upgrade) {
        manager.key(
            virtual_key,
            if pressed {
                ButtonState::Pressed
            } else {
                ButtonState::Released
            },
            modifiers,
            false,
        );
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_on_focus_changed(focused: bool) {
    if let Some(manager) = INPUT_MANAGER.get().and_then(Weak::upgrade) {
        manager.set_focus(focused);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_on_capture_changed(active: bool, mode: i32) {
    DEBUG_CAPTURE_ACTIVE.store(active, Ordering::Relaxed);
    DEBUG_CAPTURE_MODE.store(mode, Ordering::Relaxed);
    let Some(manager) = INPUT_MANAGER.get().and_then(Weak::upgrade) else {
        return;
    };

    if active {
        let mode = match mode {
            1 => MouseMode::Relative,
            2 => MouseMode::Absolute,
            _ => manager.capture_state().mouse_mode,
        };
        manager.begin_capture(mode);
    } else {
        manager.end_capture();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_request_capture() -> i32 {
    DEBUG_CAPTURE_REQUESTS.fetch_add(1, Ordering::Relaxed);
    let Some(manager) = INPUT_MANAGER.get().and_then(Weak::upgrade) else {
        return 0;
    };

    native_capture_mode(manager.request_native_capture())
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_macos_input_debug_native_event(kind: i32) {
    match kind {
        1 => {
            DEBUG_NATIVE_MOUSE_MOVES.fetch_add(1, Ordering::Relaxed);
        }
        2 => {
            DEBUG_NATIVE_MOUSE_DOWNS.fetch_add(1, Ordering::Relaxed);
        }
        3 => {
            DEBUG_NATIVE_MOUSE_UPS.fetch_add(1, Ordering::Relaxed);
        }
        4 => {
            DEBUG_NATIVE_KEYS.fetch_add(1, Ordering::Relaxed);
        }
        _ => {}
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_desktop_input_on_relative_mouse(delta_x: f64, delta_y: f64) {
    noland_macos_input_on_relative_mouse(delta_x, delta_y);
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_desktop_input_on_absolute_mouse(
    x: f64,
    y: f64,
    content_width: f64,
    content_height: f64,
) {
    noland_macos_input_on_absolute_mouse(x, y, content_width, content_height);
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_desktop_input_on_mouse_button(button: u8, pressed: bool) {
    noland_macos_input_on_mouse_button(button, pressed);
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_desktop_input_on_vertical_scroll(amount: f64, high_resolution: bool) {
    noland_macos_input_on_vertical_scroll(amount, high_resolution);
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_desktop_input_on_horizontal_scroll(amount: f64, high_resolution: bool) {
    noland_macos_input_on_horizontal_scroll(amount, high_resolution);
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_desktop_input_on_keyboard(virtual_key: u16, pressed: bool, modifiers: u8) {
    noland_macos_input_on_keyboard(virtual_key, pressed, modifiers);
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_desktop_input_on_focus_changed(focused: bool) {
    noland_macos_input_on_focus_changed(focused);
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_desktop_input_on_capture_changed(active: bool, mode: i32) {
    noland_macos_input_on_capture_changed(active, mode);
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_desktop_input_request_capture() -> i32 {
    noland_macos_input_request_capture()
}

#[unsafe(no_mangle)]
pub extern "C" fn noland_desktop_input_debug_native_event(kind: i32) {
    noland_macos_input_debug_native_event(kind);
}

fn map_mouse_button(button: u8) -> Option<MouseButton> {
    match button {
        0x01 => Some(MouseButton::Left),
        0x02 => Some(MouseButton::Middle),
        0x03 => Some(MouseButton::Right),
        0x04 => Some(MouseButton::X1),
        0x05 => Some(MouseButton::X2),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{native_capture_mode, MouseMode};

    #[test]
    fn native_capture_modes_match_platform_bridges() {
        assert_eq!(native_capture_mode(MouseMode::Relative), 1);
        assert_eq!(native_capture_mode(MouseMode::Absolute), 2);
    }
}
