# Apace

A modular HTML/CSS document, layout, paint and window host. This maintained fork includes bounded resources, image observations/revocation, top layers, incremental retirement and native control/IME fixes.

Apace is maintained by Glory and is based on [Blitz](https://github.com/DioxusLabs/blitz).
The first renamed release preserves the fork's version `0.3.0-beta.4` and existing maintenance patches.
Original authors, licenses and copyright notices are retained. Upstream projects using the
original library are not represented as users of this renamed fork.

[![CI](https://github.com/glory-rs/apace/actions/workflows/ci.yml/badge.svg)](https://github.com/glory-rs/apace/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/apace.svg)](https://crates.io/crates/apace)
[![docs.rs](https://img.shields.io/docsrs/apace)](https://docs.rs/apace)

## Dependency

```toml
[dependencies]
apace = "=0.6.1"
```

The 0.6 release family includes `apace`, `apace-dom`, `apace-traits`, `apace-paint`, `apace-html`, `apace-net`, `apace-shell`, `apace-stylo-takia` and the namespaced support crates. The WPT runner and test harness are development tools. The [desktop browser](https://github.com/glory-rs/glory/tree/main/apps/browser) and [Seven GUIs demo](https://github.com/glory-rs/glory/tree/main/examples/counter#seven-guis-on-apace) now live in Glory.

## Local development

Keep `apace`, `stylot`, `takia` and `wingy` in the same parent directory.
This branch requires Rust 1.100 or newer. It uses the local packages under
`../stylot/crates/` and shares `selectors` and `stylo_traits` from crates.io with Stylot.
The published Apace 0.6.1 package predates that change. Run
`cargo test --workspace` from the Apace checkout.

## Branches and releases

- `main` contains this project's maintained implementation, namespace and release tooling.
- `upstream-main` mirrors the upstream default branch exactly. Its scheduled/manual sync never updates `main`.
- Upstream changes are reviewed before integration into maintained `main`.
- Release tags use the `apace-v` prefix, for example `apace-v0.6.1`, preserving inherited upstream tags.

See [UPSTREAM.md](UPSTREAM.md) for provenance and [RELEASING.md](RELEASING.md) for
the explicit dependency order, checks and publication procedure. Supported platform
checks are compilation/test evidence and do not imply unperformed device or OS IME acceptance.
