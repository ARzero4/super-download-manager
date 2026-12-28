# Community roadmap

This is a backlog of investigation areas, not a list of confirmed bugs. Before opening an issue, reproduce the behavior, check whether work already exists, and agree on scope. Do not split a single change into artificial contributions.

| Area | Candidate work | Verification |
| --- | --- | --- |
| Engine | Range fallback, resume, redirects, throttling, and failure recovery | Deterministic local server fixtures |
| Test server | Document and expand small, realistic failure scenarios | Standalone example and deterministic assertions |
| CLI | Error output, accessibility, help and example scripts | CLI regression tests |
| Rules | Edge cases in filename templates, Unicode and MIME matching | Pure unit tests |
| Platform | Portable crate builds and OS-specific behavior | Windows/Linux CI; macOS investigation |
| UI | Keyboard navigation, high contrast, DPI and accessibility | Screen recordings and keyboard checks |
| Extension | Permission minimization, URL validation and native host reliability | Mock/local browser tests |
| Packaging | Reproducible builds, checksums, documentation | Clean-machine release smoke tests |
| Media | Authorized local HLS/DASH fixtures and format handling | Synthetic fixtures; DRM refusal regression checks |

The first public release should confirm install/uninstall, resume after interruption, local IPC isolation, Windows packaging and published checksums. Linux support should be described as crate-level until desktop features are independently verified.
