# Contributing

Check existing issues before starting work. Discuss larger changes first.

## Setup

Install stable Rust (rustfmt and clippy), Node.js 22+, and Git. Windows is the primary desktop target. Portable crate checks are in [.github/workflows/ci.yml](.github/workflows/ci.yml).

```sh
cargo test -p sdm-engine --locked
cargo test -p sdm-testserver --locked
cargo test -p sdm-rules --locked
node extension/build.mjs
```

Packaging: [docs/RELEASING.md](docs/RELEASING.md).

## Submitting changes

- Keep PRs focused and link the relevant issue.
- Describe the problem, fix, platform and tests run.
- Use local test fixtures. Never commit credentials, private data or unlicensed samples.
- Do not bypass DRM or access controls.
- Review and test AI-assisted work yourself; disclose material assistance.

Security issues: see [SECURITY.md](SECURITY.md).
