
## Build/lint commands

check:
  cargo check --workspace

clippy:
  cargo clippy --workspace

fmt:
  cargo +nightly fmt --all

## WPT test runner

wpt *ARGS:
  cargo run --release --package wpt {{ARGS}}


screenshot *ARGS:
  cargo run --release --example screenshot {{ARGS}}

open *ARGS:
  cargo run --release --package rdme --features log-frame-times,log-phase-times {{ARGS}}

openskia *ARGS:
  cargo run --release --package rdme --no-default-features --features skia,comrak,floats,log-frame-times,log-phase-times {{ARGS}}

opencpu *ARGS:
  cargo run --release --package rdme --no-default-features --features cpu,comrak,floats,log-frame-times,log-phase-times {{ARGS}}

dev *ARGS:
  cargo run --package rdme --features log-frame-times,log-phase-times {{ARGS}}

cpu *ARGS:
  cargo run --release --package rdme --no-default-features --features cpu,comrak,floats,log-frame-times,log-phase-times {{ARGS}}

hybrid *ARGS:
  cargo run --release --package rdme --no-default-features --features hybrid,comrak,floats,log-frame-times,log-phase-times {{ARGS}}

skia *ARGS:
  cargo run --release --package rdme --no-default-features --features skia,comrak,floats,log-frame-times,log-phase-times {{ARGS}}

skia-pixels *ARGS:
  cargo run --release --package rdme --no-default-features --features skia-pixels,comrak,floats,log-frame-times,log-phase-times {{ARGS}}

skia-softbuffer *ARGS:
  cargo run --release --package rdme --no-default-features --features skia-softbuffer,comrak,floats,log-frame-times,log-phase-times {{ARGS}}

## WASM

wasm-build APP *ARGS:
  cd examples/{{APP}} && trunk build --release --public-url ./ {{ARGS}}

wasm-serve APP *ARGS:
  cd examples/{{APP}} && trunk serve --release --public-url ./ {{ARGS}}