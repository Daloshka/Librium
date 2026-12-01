# Contributing

Use synthetic endpoints such as `example.com` or a local test server. Keep real account identifiers, captured cookies, private IP addresses from your environment, local usernames and credentials out of fixtures.

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
npm ci
npm run test:ui
python3 scripts/export-source.py --check
```

On Windows use `python` in place of `python3`. Node.js 24 or newer is needed for the jsdom and proxy probe scripts.

Run the desktop smoke check after building a release binary on Windows or macOS.

```sh
cargo build --release --locked
python3 scripts/desktop-smoke.py
```

The check starts a hidden system WebView with temporary history and ports. It exercises replay, capture, decompression, HAR import and preference storage through the desktop bridge. The Rust suite exercises the macOS PAC evaluator without changing the system proxy.

Optional media and WebSocket probes require a running proxy. Start it with an isolated `LIBRIUM_DATA_DIR`, then use the following scripts.

```sh
python3 -m pip install Pillow numpy soundfile
python3 scripts/generate-fixtures.py
node scripts/media-probe.cjs
node scripts/ws-probe.cjs
node scripts/ws-load.cjs
node scripts/stream-check.cjs
```

Third-party dependencies retain their own licenses. Check permission and attribution requirements before adding copied code, graphics or traffic samples.
