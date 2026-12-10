#![cfg_attr(docsrs, feature(doc_cfg))]

//! Apace is a modular, embeddable web engine with a native Rust API.
//!
//! It powers the native renderer in [Glory](https://github.com/glory-rs/glory).
//!
//! This crate exists to collect the most important functionality for users together in one place.
//! It does not bring any unique functionality, but rather, it re-exports the relevant crates as
//! modules. The exported crate corresponding to each module is also available in a stand-alone
//! manner, i.e. [`apace-dom`] as [`apace::dom`](crate::dom).
//!
//! [`apace-dom`]: https://docs.rs/apace-dom

use std::sync::Arc;

use anyrender_vello::VelloWindowRenderer as WindowRenderer;
#[doc(inline)]
/// Re-export of [`apace_dom`].
pub use apace_dom as dom;
use apace_dom::{DocumentConfig, UserAgentStylesheet};
#[doc(inline)]
/// Re-export of [`apace_html`]. HTML parsing on top of apace-dom
pub use apace_html as html;
use apace_html::HtmlDocument;
#[cfg(feature = "net")]
#[doc(inline)]
/// Re-export of [`apace_net`].
pub use apace_net as net;
#[doc(inline)]
/// Re-export of [`apace_paint`].
pub use apace_paint as paint;
#[doc(inline)]
/// Re-export of [`apace_shell`].
pub use apace_shell as shell;
use apace_shell::{
    ApaceApplication, ApaceShellProxy, Config, EventLoop, WindowConfig, create_default_event_loop,
};
#[doc(inline)]
/// Re-export of [`apace_traits`](https://docs.rs/apace-traits). Base types and traits for interoperability between modules
pub use apace_traits as traits;
use apace_traits::net::NetProvider;

#[cfg(feature = "net")]
#[cfg(not(target_arch = "wasm32"))]
pub fn launch_url(url: &str) {
    // Assert that url is valid
    #[cfg(feature = "tracing")]
    tracing::info!("Launching {url}");
    let url = url.to_owned();
    let url = url::Url::parse(&url).expect("Invalid url");

    // Turn on the runtime and enter it
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = rt.enter();

    let event_loop = create_default_event_loop();
    let (proxy, receiver) = ApaceShellProxy::new(event_loop.create_proxy());
    let net_provider = create_net_provider(proxy.clone());
    let application = ApaceApplication::new(proxy, receiver);

    let (url, bytes) = rt
        .block_on(net_provider.fetch_async(apace_traits::net::Request::get(url)))
        .unwrap();
    let html = String::from_utf8_lossy(bytes.as_ref());

    launch_internal(
        &html,
        Config {
            stylesheets: Vec::new(),
            base_url: Some(url),
        },
        event_loop,
        application,
        net_provider,
    )
}

pub fn launch_static_html(html: &str) {
    launch_static_html_cfg(html, Config::default())
}

pub fn launch_static_html_cfg(html: &str, cfg: Config) {
    // Turn on the runtime and enter it
    #[cfg(feature = "net")]
    #[cfg(not(target_arch = "wasm32"))]
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    #[cfg(feature = "net")]
    #[cfg(not(target_arch = "wasm32"))]
    let _guard = rt.enter();

    let event_loop = create_default_event_loop();
    let (proxy, receiver) = ApaceShellProxy::new(event_loop.create_proxy());
    let net_provider = create_net_provider(proxy.clone());
    let application = ApaceApplication::new(proxy, receiver);

    launch_internal(html, cfg, event_loop, application, net_provider)
}

fn launch_internal(
    html: &str,
    cfg: Config,
    event_loop: EventLoop,
    mut application: ApaceApplication<WindowRenderer>,
    net_provider: Arc<dyn NetProvider>,
) {
    let doc = HtmlDocument::from_html(
        html,
        DocumentConfig {
            base_url: cfg.base_url,
            ua_stylesheets: std::iter::once(UserAgentStylesheet::default_sheet())
                .chain(
                    cfg.stylesheets
                        .iter()
                        .map(|css| UserAgentStylesheet::parse(css)),
                )
                .collect(),
            net_provider: Some(net_provider),
            ..Default::default()
        },
    );
    let renderer = WindowRenderer::new();
    let window = WindowConfig::new(Box::new(doc) as _, renderer);

    // Create application

    application.add_window(window);

    // Run event loop
    event_loop.run_app(application).unwrap()
}

#[cfg(feature = "net")]
type EnabledNetProvider = apace_net::Provider;
#[cfg(not(feature = "net"))]
type EnabledNetProvider = apace_traits::net::DummyNetProvider;

fn create_net_provider(proxy: ApaceShellProxy) -> Arc<EnabledNetProvider> {
    #[cfg(feature = "net")]
    let net_provider = Arc::new(apace_net::Provider::new(Some(Arc::new(proxy))));
    #[cfg(not(feature = "net"))]
    let net_provider = {
        use apace_traits::net::DummyNetProvider;

        // This isn't used without the net feature, so ignore it here to not
        // get unused warnings.
        let _ = event_loop;
        Arc::new(DummyNetProvider::default())
    };

    net_provider
}
