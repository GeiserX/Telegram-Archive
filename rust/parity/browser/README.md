# Dark-mode demo checks

Run from the repository root with FFmpeg, Chrome, Node and the two Rust binaries available.

```sh
cargo build --locked --manifest-path rust/Cargo.toml --bin generate-dummy-db --bin telegram-archive-viewer
work=$(mktemp -d)
rust/target/debug/generate-dummy-db --data-dir "$work/sample"
npm ci --ignore-scripts --prefix rust/parity/browser
CHROME_CHANNEL=chrome python3 rust/parity/browser/demo.py "$work/sample" "$work/screens" rust/target/debug/telegram-archive-viewer
```

Use only a freshly generated demo. The check copies it to a temporary directory, starts a loopback viewer with synthetic login details and blocks browser requests to other origins. It checks the dark palette and chat list, decodes all four album pictures, and requires both video and voice playback to advance. It saves the list, conversation and album at desktop and mobile sizes. Inspect all six screenshots in the output directory.
