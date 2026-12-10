use std::any::Any;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

#[cfg(feature = "accessibility")]
use apace_accesskit_adapter::WindowEvent as AccessKitEvent;
use apace_traits::navigation::NavigationOptions;
use apace_traits::net::NetWaker;
use futures_util::task::ArcWake;
use wingy::event_loop::EventLoopProxy;
use wingy::window::WindowId;

#[derive(Debug, Clone)]
pub enum ApaceShellEvent {
    SetClipboardText {
        text: String,
    },
    RequestClipboardText {
        window_id: WindowId,
    },
    Poll {
        window_id: WindowId,
    },

    /// The renderer for this window has finished its async initialization. The
    /// embedder should call `View::complete_resume` to transition the view into
    /// an active state.
    ResumeReady {
        window_id: WindowId,
    },

    RequestRedraw {
        doc_id: usize,
    },

    /// Close a window programmatically (e.g. a custom titlebar close button).
    /// Handled identically to `WindowEvent::CloseRequested`.
    CloseWindow {
        window_id: WindowId,
    },

    /// An accessibility event from `accesskit`.
    #[cfg(feature = "accessibility")]
    Accessibility {
        window_id: WindowId,
        data: Arc<AccessKitEvent>,
    },

    /// An arbitrary event from the Apace embedder
    Embedder(Arc<dyn Any + Send + Sync>),

    /// Navigate to another URL (triggered by e.g. clicking a link)
    Navigate(Box<NavigationOptions>),

    /// Navigate to another URL (triggered by e.g. clicking a link)
    NavigationLoad {
        url: String,
        contents: String,
        retain_scroll_position: bool,
        is_md: bool,
    },

    /// Delivered after the WASM resize-debounce window expires. Route to
    /// `View::apply_pending_resize_if_settled`, which applies the pending
    /// size iff motion has actually settled.
    #[cfg(target_arch = "wasm32")]
    ResizeSettleCheck {
        window_id: WindowId,
    },
}
impl ApaceShellEvent {
    pub fn embedder_event<T: Any + Send + Sync>(value: T) -> Self {
        let boxed = Arc::new(value) as Arc<dyn Any + Send + Sync>;
        Self::Embedder(boxed)
    }
}

#[derive(Clone)]
pub struct ApaceShellProxy(Arc<ApaceShellProxyInner>);
pub struct ApaceShellProxyInner {
    wingy_proxy: EventLoopProxy,
    sender: Sender<ApaceShellEvent>,
}

impl ApaceShellProxy {
    pub fn new(wingy_proxy: EventLoopProxy) -> (Self, Receiver<ApaceShellEvent>) {
        let (sender, receiver) = channel();
        let proxy = Self(Arc::new(ApaceShellProxyInner {
            wingy_proxy,
            sender,
        }));
        (proxy, receiver)
    }

    pub fn wake_up(&self) {
        self.0.wingy_proxy.wake_up();
    }
    pub fn send_event(&self, event: impl Into<ApaceShellEvent>) {
        self.send_event_impl(event.into());
    }
    fn send_event_impl(&self, event: ApaceShellEvent) {
        let _ = self.0.sender.send(event);
        self.wake_up();
    }
}

impl NetWaker for ApaceShellProxy {
    fn wake(&self, client_id: usize) {
        self.send_event_impl(ApaceShellEvent::RequestRedraw { doc_id: client_id })
    }
}

/// Create a waker that will send a poll event to the event loop.
///
/// This lets the VirtualDom "come up for air" and process events while the main thread is blocked
/// by the WebView.
///
/// All other IO lives in the Tokio runtime,
pub fn create_waker(proxy: &ApaceShellProxy, id: WindowId) -> std::task::Waker {
    struct DomHandle {
        proxy: ApaceShellProxy,
        id: WindowId,
    }
    impl ArcWake for DomHandle {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            let event = ApaceShellEvent::Poll {
                window_id: arc_self.id,
            };
            arc_self.proxy.send_event(event)
        }
    }

    let proxy = proxy.clone();
    futures_util::task::waker(Arc::new(DomHandle { id, proxy }))
}
