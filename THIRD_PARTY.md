# Third-party review (release prerequisite)

MIT OR Apache-2.0 applies to SDM original code only. Preserve applicable notices for dependencies and assets. This file records review work, not a completed license inventory.

- Slint UI: confirm the applicable license and distribution attribution requirements; see https://slint.dev/legal/royalty-free/ and the licensing options on the official site.
- Extension icons have a procedural generator in `extension/tools/make_icons.py`. Existing Fluent UI icon license: `apps/sdm-ui/ui/icons/LICENSE-fluentui-system-icons.txt`; verify notices and attribution in release packages.
- Rust/JavaScript dependencies, native media and torrent helper libraries, installers, and any managed binaries must be inventoried before distribution.
- Media mux tests document synthetic FFmpeg testsrc/sine generation. Verify the remaining fixtures before distributing binaries or additional sample media.
- Review extension permission declarations and privacy documentation before marketplace submission.
