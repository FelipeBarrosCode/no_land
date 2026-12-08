use std::{
    ffi::c_void,
    sync::atomic::{AtomicBool, Ordering},
};

use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};

#[cfg(all(target_os = "macos", not(test)))]
unsafe extern "C" {
    fn noland_macos_resolve_stream_target_view(ns_view: *mut c_void) -> *mut c_void;
}
use tauri::{AppHandle, Manager, Runtime, Window};

use crate::moonlight::{
    domain::MoonlightError, native, platform::desktop_input::uninstall_native_stream_input,
};

pub const STREAM_WINDOW_LABEL: &str = "moonlight-stream";

#[derive(Debug, Default)]
pub struct StreamWindowCloseState {
    allow_close: AtomicBool,
    closing_in_progress: AtomicBool,
}

impl StreamWindowCloseState {
    pub fn allow_close(&self) -> bool {
        self.allow_close.load(Ordering::SeqCst)
    }

    pub fn set_allow_close(&self, value: bool) {
        self.allow_close.store(value, Ordering::SeqCst);
    }

    pub fn begin_close_intercept(&self) -> bool {
        !self.closing_in_progress.swap(true, Ordering::SeqCst)
    }

    pub fn finish_close_intercept(&self) {
        self.closing_in_progress.store(false, Ordering::SeqCst);
    }

    pub fn reset(&self) {
        self.allow_close.store(false, Ordering::SeqCst);
        self.closing_in_progress.store(false, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NativeSurfaceDescriptor {
    pub surface_type: native::nl_surface_type_t,
    pub window_handle: usize,
    pub display_handle: usize,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
}

impl NativeSurfaceDescriptor {
    pub fn to_native(&self) -> native::nl_surface_descriptor_t {
        native::nl_surface_descriptor_t {
            surface_type: self.surface_type,
            window_handle: self.window_handle as *mut c_void,
            display_handle: self.display_handle as *mut c_void,
            width: self.width,
            height: self.height,
            scale_factor: self.scale_factor,
        }
    }
}

pub fn create_or_reuse_stream_window<R: Runtime>(
    app: &AppHandle<R>,
    width: u32,
    height: u32,
    title: &str,
) -> Result<Window<R>, MoonlightError> {
    if let Some(window) = app.get_window(STREAM_WINDOW_LABEL) {
        app.state::<StreamWindowCloseState>().reset();
        let _ = window.set_fullscreen(false);
        let _ = window.set_title(title);
        // GTK must map the window before Wayland exposes its native surface.
        #[cfg(target_os = "linux")]
        window
            .show()
            .map_err(|error| MoonlightError::Native(error.to_string()))?;
        #[cfg(not(target_os = "linux"))]
        window
            .hide()
            .map_err(|error| MoonlightError::Native(error.to_string()))?;
        return Ok(window);
    }

    app.state::<StreamWindowCloseState>().reset();
    let builder = tauri::window::WindowBuilder::new(app, STREAM_WINDOW_LABEL)
        .title(title)
        .inner_size(width as f64, height as f64)
        .resizable(true)
        .decorations(cfg!(target_os = "macos"))
        // A hidden GTK window may not have a GdkWindow/wl_surface yet. Input
        // installation and renderer attachment both need it before stream start.
        .visible(cfg!(target_os = "linux"));
    #[cfg(target_os = "macos")]
    let builder = builder
        .title_bar_style(tauri::utils::TitleBarStyle::Overlay)
        .hidden_title(true);
    #[cfg(target_os = "windows")]
    let builder = builder.shadow(true);
    let window = builder
        .build()
        .map_err(|error| MoonlightError::Native(error.to_string()))?;
    #[cfg(target_os = "linux")]
    {
        track_linux_surface_size(&window);
        track_linux_surface_visibility(&window);
    }
    Ok(window)
}

// Fullscreen is requested after the initial surface attachment. Keep the native
// render rectangle in sync with GTK's actual allocation, not the stream size.
#[cfg(target_os = "linux")]
fn track_linux_surface_size<R: Runtime>(window: &Window<R>) {
    let (updates, mut pending) = tokio::sync::watch::channel(None);
    // Bind to this window instance, never a later window with the same label.
    let event_window = window.clone();
    let alive = std::sync::Arc::new(AtomicBool::new(true));
    let event_alive = alive.clone();
    window.on_window_event(move |event| match event {
        tauri::WindowEvent::Resized(_) | tauri::WindowEvent::ScaleFactorChanged { .. } => {
            if !event_alive.load(Ordering::SeqCst) {
                return;
            }
            let Some(manager) =
                event_window.try_state::<crate::moonlight::composition::MoonlightManager>()
            else {
                return;
            };
            // Capture the lease before resolving geometry, not later in the worker.
            let Some(attachment) = manager.runtime.surface_attachment() else {
                return;
            };
            match stream_window_surface_descriptor(&event_window) {
                Ok(mut surface) if attachment.matches(&surface) => {
                    // The event carries the new physical allocation; querying
                    // inner_size during dispatch may still return the old one.
                    let size = match event {
                        tauri::WindowEvent::Resized(size) => size,
                        tauri::WindowEvent::ScaleFactorChanged { new_inner_size, .. } => {
                            new_inner_size
                        }
                        _ => unreachable!(),
                    };
                    surface.width = size.width;
                    surface.height = size.height;
                    if surface.width == 0 || surface.height == 0 {
                        return;
                    }
                    updates.send_replace(Some((attachment.epoch, surface)));
                }
                Ok(_) => {}
                Err(error) => eprintln!("[moonlight-window] resize surface unavailable: {error}"),
            }
        }
        tauri::WindowEvent::Destroyed => {
            event_alive.store(false, Ordering::SeqCst);
            updates.send_replace(None);
        }
        _ => {}
    });

    let app = window.app_handle().clone();
    tauri::async_runtime::spawn(async move {
        // Coalesce geometry updates; only the actor may validate the attachment
        // lease and resize. A resize must never establish an attachment.
        while pending.changed().await.is_ok() {
            let Some((epoch, surface)) = pending.borrow_and_update().clone() else {
                break;
            };
            let Some(manager) = app.try_state::<crate::moonlight::composition::MoonlightManager>()
            else {
                continue;
            };
            if let Err(error) = manager
                .runtime
                .resize_surface(epoch, surface, alive.clone())
                .await
            {
                eprintln!("[moonlight-window] failed to resize stream surface: {error}");
            }
        }
    });
}

// GTK mapping and iconification are independent of keyboard focus. Keep all
// queries on the UI thread and stamp events with the attachment lease there.
#[cfg(target_os = "linux")]
fn linux_surface_visible(window: &gtk::ApplicationWindow) -> bool {
    use gtk::prelude::*;
    window.is_mapped()
        && !window
            .window()
            .is_some_and(|window| window.state().contains(gtk::gdk::WindowState::ICONIFIED))
}

#[cfg(target_os = "linux")]
fn track_linux_surface_visibility<R: Runtime>(window: &Window<R>) {
    use gtk::prelude::*;
    let ui_window = window.clone();
    if let Err(error) = window.run_on_main_thread(move || {
        let Some(manager) = ui_window.try_state::<crate::moonlight::composition::MoonlightManager>() else {
            return;
        };
        let runtime = manager.runtime.clone();
        let gtk_window = match ui_window.gtk_window() {
            Ok(window) => window,
            Err(error) => {
                eprintln!("[moonlight-window] GTK visibility unavailable: {error}");
                return;
            }
        };
        let identity = match stream_window_surface_descriptor(&ui_window) {
            Ok(surface) => surface,
            Err(error) => {
                eprintln!("[moonlight-window] visibility surface unavailable: {error}");
                return;
            }
        };
        let alive = std::sync::Arc::new(AtomicBool::new(true));
        // Do not coalesce hide/show: even a brief hide must invalidate references.
        let (updates, mut pending) = tokio::sync::mpsc::unbounded_channel();
        let publish = {
            let runtime = runtime.clone();
            let identity = identity.clone();
            let alive = alive.clone();
            let updates = updates.clone();
            move |visible| {
                if !alive.load(Ordering::SeqCst) { return; }
                if let Some(attachment) = runtime.surface_attachment().filter(|lease| lease.matches(&identity)) {
                    let _ = updates.send(Some((attachment.epoch, visible)));
                }
            }
        };
        let mapped = publish.clone();
        gtk_window.connect_map(move |window| mapped(linux_surface_visible(window)));
        let unmapped = publish.clone();
        gtk_window.connect_unmap(move |_| unmapped(false));
        let state_changed = publish.clone();
        gtk_window.connect_window_state_event(move |window, event| {
            state_changed(window.is_mapped()
                && !event.new_window_state().contains(gtk::gdk::WindowState::ICONIFIED));
            gtk::glib::Propagation::Proceed
        });
        let destroy_alive = alive.clone();
        let destroy_updates = updates.clone();
        gtk_window.connect_destroy(move |_| {
            destroy_alive.store(false, Ordering::SeqCst);
            let _ = destroy_updates.send(None);
        });
        let mut attachments = runtime.subscribe_surface_attachment();
        publish(linux_surface_visible(&gtk_window));
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::select! {
                    update = pending.recv() => {
                        let Some(Some((epoch, visible))) = update else { break; };
                        if let Err(error) = runtime.set_surface_visible(epoch, identity.clone(), visible, alive.clone()).await {
                            eprintln!("[moonlight-window] failed to update stream visibility: {error}");
                        }
                    }
                    changed = attachments.changed() => {
                        if changed.is_err() || !alive.load(Ordering::SeqCst) { break; }
                        let Some(attachment) = attachments.borrow_and_update().clone() else { continue; };
                        if !attachment.matches(&identity) { continue; }
                        let snapshot_window = ui_window.clone();
                        let snapshot_alive = alive.clone();
                        let snapshot_updates = updates.clone();
                        // Capture the epoch BEFORE queueing the UI-thread snapshot.
                        if let Err(error) = ui_window.run_on_main_thread(move || {
                            if !snapshot_alive.load(Ordering::SeqCst) { return; }
                            if let Ok(window) = snapshot_window.gtk_window() {
                                let _ = snapshot_updates.send(Some((attachment.epoch, linux_surface_visible(&window))));
                            }
                        }) {
                            eprintln!("[moonlight-window] visibility snapshot unavailable: {error}");
                        }
                    }
                }
            }
        });
    }) {
        eprintln!("[moonlight-window] could not install GTK visibility tracking: {error}");
    }
}

pub fn close_stream_window<R: Runtime>(app: &AppHandle<R>) -> Result<(), MoonlightError> {
    app.state::<StreamWindowCloseState>().set_allow_close(true);
    app.state::<StreamWindowCloseState>()
        .finish_close_intercept();
    if let Some(window) = app.get_window(STREAM_WINDOW_LABEL) {
        let _ = uninstall_native_stream_input(&window);
        window
            .close()
            .map_err(|error| MoonlightError::Native(error.to_string()))?;
    }
    Ok(())
}

pub fn stream_window_surface_descriptor<R: Runtime>(
    window: &Window<R>,
) -> Result<NativeSurfaceDescriptor, MoonlightError> {
    let size = window
        .inner_size()
        .map_err(|error| MoonlightError::Native(error.to_string()))?;
    let scale_factor = window
        .scale_factor()
        .map_err(|error| MoonlightError::Native(error.to_string()))? as f32;
    let raw_window = window
        .window_handle()
        .map_err(|error| {
            MoonlightError::Native(format!("stream window surface unavailable: {error}"))
        })?
        .as_raw();
    let raw_display = window
        .display_handle()
        .map_err(|error| {
            MoonlightError::Native(format!("stream display handle unavailable: {error}"))
        })?
        .as_raw();

    surface_descriptor_from_raw_handles(
        raw_window,
        raw_display,
        size.width,
        size.height,
        scale_factor,
    )
}

fn surface_descriptor_from_raw_handles(
    raw_window: RawWindowHandle,
    raw_display: RawDisplayHandle,
    width: u32,
    height: u32,
    scale_factor: f32,
) -> Result<NativeSurfaceDescriptor, MoonlightError> {
    match raw_window {
        RawWindowHandle::AppKit(handle) => {
            let resolved_view = {
                #[cfg(all(target_os = "macos", not(test)))]
                {
                    let resolved =
                        unsafe { noland_macos_resolve_stream_target_view(handle.ns_view.as_ptr()) };
                    if resolved.is_null() {
                        handle.ns_view.as_ptr()
                    } else {
                        resolved
                    }
                }
                #[cfg(any(not(target_os = "macos"), test))]
                {
                    handle.ns_view.as_ptr()
                }
            };
            Ok(NativeSurfaceDescriptor {
                surface_type: native::nl_surface_type_NL_SURFACE_MACOS_NSVIEW,
                window_handle: resolved_view as usize,
                display_handle: match raw_display {
                    RawDisplayHandle::AppKit(_) => 0,
                    _ => 0,
                },
                width,
                height,
                scale_factor,
            })
        }
        RawWindowHandle::Win32(handle) => Ok(NativeSurfaceDescriptor {
            surface_type: native::nl_surface_type_NL_SURFACE_WINDOWS_HWND,
            window_handle: handle.hwnd.get() as usize,
            display_handle: handle
                .hinstance
                .map(|value| value.get() as usize)
                .unwrap_or(0),
            width,
            height,
            scale_factor,
        }),
        RawWindowHandle::Xlib(handle) => {
            let display_handle = match raw_display {
                RawDisplayHandle::Xlib(display) => display
                    .display
                    .map(|value| value.as_ptr() as usize)
                    .unwrap_or(0),
                _ => 0,
            };
            Ok(NativeSurfaceDescriptor {
                surface_type: native::nl_surface_type_NL_SURFACE_X11_WINDOW,
                window_handle: handle.window as usize,
                display_handle,
                width,
                height,
                scale_factor,
            })
        }
        RawWindowHandle::Wayland(handle) => {
            let display_handle = match raw_display {
                RawDisplayHandle::Wayland(display) => display.display.as_ptr() as usize,
                _ => 0,
            };
            Ok(NativeSurfaceDescriptor {
                surface_type: native::nl_surface_type_NL_SURFACE_WAYLAND_SURFACE,
                window_handle: handle.surface.as_ptr() as usize,
                display_handle,
                width,
                height,
                scale_factor,
            })
        }
        other => Err(MoonlightError::Native(format!(
            "unsupported raw window handle for moonlight stream surface: {other:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::{ffi::c_void, num::NonZeroIsize, ptr::NonNull};

    use raw_window_handle::{
        AppKitDisplayHandle, AppKitWindowHandle, RawDisplayHandle, RawWindowHandle,
        Win32WindowHandle, WindowsDisplayHandle,
    };

    use super::surface_descriptor_from_raw_handles;
    use crate::moonlight::native;

    #[test]
    fn maps_appkit_surface_descriptor() {
        let view = NonNull::<c_void>::dangling();
        let descriptor = surface_descriptor_from_raw_handles(
            RawWindowHandle::AppKit(AppKitWindowHandle::new(view)),
            RawDisplayHandle::AppKit(AppKitDisplayHandle::new()),
            1920,
            1080,
            2.0,
        )
        .unwrap();
        assert_eq!(
            descriptor.surface_type,
            native::nl_surface_type_NL_SURFACE_MACOS_NSVIEW
        );
        assert_eq!(descriptor.window_handle, view.as_ptr() as usize);
    }

    #[test]
    fn maps_win32_surface_descriptor() {
        let hwnd = NonZeroIsize::new(100).unwrap();
        let descriptor = surface_descriptor_from_raw_handles(
            RawWindowHandle::Win32(Win32WindowHandle::new(hwnd)),
            RawDisplayHandle::Windows(WindowsDisplayHandle::new()),
            1280,
            720,
            1.0,
        )
        .unwrap();
        assert_eq!(
            descriptor.surface_type,
            native::nl_surface_type_NL_SURFACE_WINDOWS_HWND
        );
        assert_eq!(descriptor.window_handle, 100isize as usize);
    }
}
