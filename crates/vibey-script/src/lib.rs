//! JavaScript execution on top of Apace
//!
//! This crate implements a [`ScriptDocument`]: a wrapper around a
//! [`BaseDocument`](apace_dom::BaseDocument) which can execute the JavaScript contained in (or
//! referenced by) the document's `<script>` tags using the [Boa](https://boajs.dev) JavaScript engine, and which exposes JavaScript DOM APIs
//! (`document`, elements, events, timers, etc) backed by `apace-dom` to the scripts it runs.
//!
//! It is capable of running real-world JavaScript frameworks such as [Preact](https://preactjs.com/).
//!
//! ### Example
//!
//! ```rust
//! use apace_dom::DocumentConfig;
//! use apace_vibey_script::ScriptDocument;
//!
//! # fn run_example() {
//! let mut doc = ScriptDocument::from_html(
//!     r#"
//!         <div id="root"></div>
//!         <script>
//!             const el = document.createElement("h1");
//!             el.textContent = "Hello from JS";
//!             document.getElementById("root").appendChild(el);
//!         </script>
//!     "#,
//!     DocumentConfig::default(),
//! );
//! doc.execute_scripts();
//! # }
//! # // Boa in debug builds can exceed the default Windows executable stack.
//! # #[cfg(windows)]
//! # std::thread::Builder::new().stack_size(8 * 1024 * 1024)
//! #     .spawn(run_example).unwrap().join().unwrap();
//! # #[cfg(not(windows))]
//! # run_example();
//! ```

#![allow(clippy::collapsible_if)]

mod clock;
mod document;
mod dom;
mod event_handler;
mod fetch;
mod inner_text;
mod runtime;
mod state;
mod timers;

pub use document::ScriptDocument;
pub use fetch::{DefaultScriptFetcher, FetchError, ScriptFetcher, document_may_load};
