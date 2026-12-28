# Super Download Manager

A native Rust download manager with a Slint interface, browser extension, CLI and local automation API.

**Status:** in development. Windows is the primary desktop target; portable crates have Linux CI configuration. Installation packages are pending release verification.

## Features

- Adaptive HTTP(S) and FTP(S) downloads, with resume, segmentation and rate limiting.
- Download queue, rules, SQLite history and browser capture.
- Torrent support and authorized, non-DRM HLS/DASH handling.
- CLI, MCP server and deterministic network test fixtures.

## Development

Install stable Rust and Node.js. See [the CI workflow](.github/workflows/ci.yml) for platform-specific checks.

```sh
cargo test -p sdm-engine --locked
cargo test -p sdm-rules --locked
cargo test -p sdm-testserver --locked
node extension/build.mjs
```

Windows packaging: [docs/RELEASING.md](docs/RELEASING.md).

## Project structure

| Directory | Purpose |
| --- | --- |
| `crates/sdm-engine` | Download engine |
| `crates/sdm-testserver` | Local network fixtures |
| `crates/sdm-core` | Scheduling and persistence |
| `crates/sdm-media`, `sdm-torrent` | Media and torrent services |
| `crates/sdm-rules`, `sdm-ipc`, `sdm-proto`, `sdm-platform` | Rules, protocol and OS integration |
| `apps/` | Service, UI, CLI, MCP and native host |
| `extension/`, `webui/` | Browser and web interfaces |

## Contributing

[Development guide](CONTRIBUTING.md) · [Roadmap](docs/COMMUNITY_ROADMAP.md) · [Security](SECURITY.md)

## License

SDM's original code is licensed under [MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE). Third-party components retain their own licenses; see [third-party review](THIRD_PARTY.md). Binary distribution is pending release checks.
