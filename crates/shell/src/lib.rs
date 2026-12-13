#![cfg_attr(docsrs, feature(doc_cfg))]

//! Event loop, windowing and system integration.
//!
//! ## Feature flags
//!  - `default`: Enables the features listed below.
//!  - `accessibility`: Enables [`accesskit`] accessibility support.
//!  - `hot-reload`: Enables hot-reloading of Dioxus RSX.
//!  - `tracing`: Enables tracing support.

mod application;
mod convert_events;
mod event;
mod frame_profile;
mod ime;
mod net;
mod window;

#[cfg(feature = "accessibility")]
mod accessibility;

use std::sync::Arc;

#[cfg(all(
    feature = "file-dialog",
    any(
        target_os = "windows",
        target_os = "macos",
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    )
))]
use apace_traits::shell::FileDialogFilter;
use apace_traits::shell::{ImePurpose, ShellProvider};
use wingy::cursor::{Cursor, CursorIcon};
use wingy::dpi::{LogicalPosition, LogicalSize};
pub use wingy::event_loop::{ControlFlow, EventLoop, EventLoopProxy};
use wingy::window::ImeRequestData;
pub use wingy::window::Window;

pub use crate::application::ApaceApplication;
pub use crate::event::{ApaceShellEvent, ApaceShellProxy};
pub use crate::frame_profile::{FrameProfile, FrameSample, RecordingSample};
#[cfg(feature = "data-uri")]
pub use crate::net::DataUriNetProvider;
pub use crate::window::{View, WindowConfig};

#[derive(Default)]
pub struct Config {
    pub stylesheets: Vec<String>,
    pub base_url: Option<String>,
}

/// Build an event loop for the application
pub fn create_default_event_loop() -> EventLoop {
    let mut ev_builder = EventLoop::builder();
    #[cfg(target_os = "android")]
    {
        use wingy::platform::android::EventLoopBuilderExtAndroid;
        ev_builder.with_android_app(current_android_app());
    }

    let event_loop = ev_builder.build().unwrap();
    event_loop.set_control_flow(ControlFlow::Wait);

    event_loop
}

#[cfg(target_os = "android")]
static ANDROID_APP: std::sync::OnceLock<android_activity::AndroidApp> = std::sync::OnceLock::new();

#[cfg(target_os = "android")]
#[cfg_attr(docsrs, doc(cfg(target_os = "android")))]
/// Set the current [`AndroidApp`](android_activity::AndroidApp).
pub fn set_android_app(app: android_activity::AndroidApp) {
    ANDROID_APP.set(app).unwrap()
}

#[cfg(target_os = "android")]
#[cfg_attr(docsrs, doc(cfg(target_os = "android")))]
/// Get the current [`AndroidApp`](android_activity::AndroidApp).
/// This will panic if the android activity has not been setup with [`set_android_app`].
pub fn current_android_app() -> android_activity::AndroidApp {
    ANDROID_APP.get().unwrap().clone()
}

pub struct ApaceShellProvider {
    window: Arc<dyn Window>,
    proxy: ApaceShellProxy,
    doc_id: usize,
    ime: ime::Ime,
}
impl ApaceShellProvider {
    pub fn new(window: Arc<dyn Window>, proxy: ApaceShellProxy, doc_id: usize) -> Self {
        Self {
            window,
            proxy,
            doc_id,
            ime: ime::Ime::default(),
        }
    }
}

impl ShellProvider for ApaceShellProvider {
    fn set_ime_purpose(&self, purpose: ImePurpose) {
        self.ime
            .update(ime::purpose(purpose == ImePurpose::Password), |request| {
                self.window.request_ime_update(request)
            });
    }
    fn request_redraw(&self) {
        self.proxy.send_event(ApaceShellEvent::RequestRedraw {
            doc_id: self.doc_id,
        });
    }
    fn set_cursor(&self, icon: Option<CursorIcon>) {
        match icon {
            Some(icon) => {
                self.window.set_cursor_visible(true);
                self.window.set_cursor(Cursor::Icon(icon));
            }
            None => {
                self.window.set_cursor(Cursor::Icon(CursorIcon::Default));
                self.window.set_cursor_visible(false)
            }
        }
    }
    fn set_window_title(&self, title: String) {
        self.window.set_title(&title);
    }
    fn set_ime_enabled(&self, is_enabled: bool) {
        self.ime.set_enabled(
            is_enabled,
            || self.window.ime_capabilities(),
            |request| self.window.request_ime_update(request),
        );
    }

    fn set_ime_cursor_area(&self, x: f32, y: f32, width: f32, height: f32) {
        self.ime.update(
            ImeRequestData::default().with_cursor_area(
                LogicalPosition::new(x, y).into(),
                LogicalSize::new(width, height).into(),
            ),
            |request| self.window.request_ime_update(request),
        );
    }

    fn invalidate_ime_context(&self) {
        self.ime.invalidate_context();
    }

    fn supports_ime_surrounding_text(&self) -> bool {
        cfg!(any(
            target_os = "ios",
            all(target_os = "android", feature = "android-game-activity")
        ))
    }
    fn set_ime_surrounding_text(&self, text: &str, cursor: usize, anchor: usize) {
        #[cfg(any(
            target_os = "ios",
            all(target_os = "android", feature = "android-game-activity")
        ))]
        if let Ok(context) = wingy::window::ImeSurroundingText::new(text.to_owned(), cursor, anchor)
        {
            self.ime.update(
                ImeRequestData::default().with_surrounding_text(context),
                |request| self.window.request_ime_update(request),
            );
        }
        #[cfg(not(any(
            target_os = "ios",
            all(target_os = "android", feature = "android-game-activity")
        )))]
        let _ = (text, cursor, anchor);
    }

    fn request_window_close(&self) {
        self.proxy.send_event(ApaceShellEvent::CloseWindow {
            window_id: self.window.id(),
        });
    }
    fn set_window_minimized(&self, minimized: bool) {
        self.window.set_minimized(minimized);
    }
    fn set_window_maximized(&self, maximized: bool) {
        self.window.set_maximized(maximized);
    }
    fn is_window_maximized(&self) -> bool {
        self.window.is_maximized()
    }
    fn set_window_decorations(&self, decorations: bool) {
        self.window.set_decorations(decorations);
    }
    fn drag_window(&self) {
        let _ = self.window.drag_window();
    }

    #[cfg(all(
        feature = "clipboard",
        any(
            target_os = "windows",
            target_os = "macos",
            target_os = "linux",
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        )
    ))]
    fn get_clipboard_text(&self) -> Result<String, apace_traits::shell::ClipboardError> {
        let mut cb = arboard::Clipboard::new().map_err(|_| apace_traits::shell::ClipboardError)?;
        cb.get_text()
            .map_err(|_| apace_traits::shell::ClipboardError)
    }

    fn request_clipboard_text(&self) -> Result<(), apace_traits::shell::ClipboardError> {
        self.proxy
            .send_event(ApaceShellEvent::RequestClipboardText {
                window_id: self.window.id(),
            });
        Ok(())
    }

    fn set_clipboard_text(&self, text: String) -> Result<(), apace_traits::shell::ClipboardError> {
        self.proxy
            .send_event(ApaceShellEvent::SetClipboardText { text });
        Ok(())
    }

    #[cfg(all(
        feature = "file-dialog",
        any(
            target_os = "windows",
            target_os = "macos",
            target_os = "linux",
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        )
    ))]
    fn open_file_dialog(
        &self,
        multiple: bool,
        filter: Option<FileDialogFilter>,
    ) -> Vec<std::path::PathBuf> {
        let mut dialog = rfd::FileDialog::new();
        if let Some(FileDialogFilter { name, extensions }) = filter {
            dialog = dialog.add_filter(&name, &extensions);
        }
        let files = if multiple {
            dialog.pick_files()
        } else {
            dialog.pick_file().map(|file| vec![file])
        };
        files.unwrap_or_default()
    }
}
