# Releasing SDM

How a version of Super Download Manager goes from the source tree to users: build and pack
(`scripts/package.ps1`), sign, publish the update feed and downloads, then update the
winget and Scoop manifests. ROADMAP items 7.1, 7.3, 7.4 and 7.5.

Nothing here uploads anything on its own. Where files go is your decision (see
[Decisions](#decisions-only-you-can-make)).

## What a release contains

`scripts/package.ps1` builds the release binaries and the browser extension, then packs
them with [Velopack](https://velopack.io) into `dist/`:

| File | What it is |
|---|---|
| `SuperDownloadManager.App-win-Setup.exe` | The installer. Per user, no admin rights, no questions; starts SDM when done. |
| `SuperDownloadManager.App-win-Portable.zip` | The same app as a folder that runs from anywhere (Scoop uses it). |
| `SuperDownloadManager.App-<ver>-full.nupkg` | Full update package. |
| `SuperDownloadManager.App-<ver>-delta.nupkg` | Delta from the previous release (only when that release was in `dist/` or fetched with `-PreviousFeed`). |
| `releases.win.json`, `RELEASES`, `assets.win.json` | The update feed index (channel `win`; a `-Channel beta` build writes `releases.beta.json`). |
| `sdm-extension-chromium-<ver>.zip`, `sdm-extension-firefox-<ver>.zip` | The extension, ready for the Chrome Web Store / Edge Add-ons / AMO (ROADMAP 7.6). |
| `SHA256SUMS.txt` | Checksums of everything above. |

The app folder inside the packages holds `sdm.exe` (service, the Velopack main exe),
`sdm-ui.exe`, `sdm-host.exe`, `sdm-cli.exe`, `sdm.ico`, the unpacked extension
(`extension\chromium`, `extension\firefox`) and `README.md`.

## Requirements

- Rust (stable), Node.js, and the **.NET SDK 8 or newer** (`winget install Microsoft.DotNet.SDK.8`).
  Velopack's packer `vpk` is a .NET tool, pinned in `.config/dotnet-tools.json` to the same
  version as the `velopack` crate in `apps/sdm-service/Cargo.toml` (1.2.161). Update both
  together. The script runs `dotnet tool restore`; nothing is installed globally.
- For signing: a code-signing certificate or an Azure Artifact Signing account (below).

## Steps

1. **Set the version** in the root `Cargo.toml` (`[workspace.package] version`) and commit.
   Velopack needs SemVer: `0.7.0`, `0.7.1-beta.1`.
2. **Write release notes** (Markdown), e.g. `notes.md`. They travel inside the package and are
   what `update.check` / `sdm-cli update check` show.
3. **Package**:

   ```powershell
   scripts\package.ps1 -Notes notes.md -PreviousFeed https://downloads.example.com/sdm/updates
   ```

   `-PreviousFeed` fetches the latest published release into `dist/` first so a delta package
   is built. Without it, keep the previous release's files in `dist/` (Velopack diffs against
   the newest full package it finds there). `-Channel beta` builds a beta channel; installed
   copies stay on the channel they were installed from.
4. **Sign** (public releases): add `-Sign` and one way of signing, see
   [Code signing](#code-signing).
5. **Test** on a clean Windows VM (ROADMAP 7.3 "done when"): run Setup.exe → SDM starts, the
   tray icon shows, the Start menu has *Super Download Manager*, Settings › Apps lists it;
   load the extension and capture a download; install the next version through the feed
   (`sdm-cli update check`, `sdm-cli update apply`); uninstall from Settings › Apps → only
   `%LOCALAPPDATA%\SuperDownloadManager` (your list and settings) is left.
6. **Publish** the whole `dist/` folder (minus the extension zips if you like) to the update
   feed location, and Setup.exe / the portable zip to wherever users download from.
   Upload the new files *before* replacing `releases.win.json`, so clients never see an
   index pointing at missing packages.
7. **Package managers**: `scripts\update-manifests.ps1 -BaseUrl <download URL>` fills the
   winget and Scoop manifests from `dist/` (see [winget and Scoop](#winget-and-scoop)).
8. **Tag** the commit `v<version>`. With a GitHub remote, the tag also runs
   `.github/workflows/release.yml`, which does steps 3–4 on a clean runner.

## What the installer does

Velopack installs per user into `%LOCALAPPDATA%\SuperDownloadManager.App\`:

```text
Update.exe            updater / uninstaller (Velopack)
Super Download Manager.exe   Velopack's launcher stub for current\sdm.exe
current\              the app: sdm.exe, sdm-ui.exe, sdm-host.exe, sdm-cli.exe, sdm.ico, extension\
packages\             downloaded update packages
```

The id `SuperDownloadManager.App` is deliberately different from the data folder
`%LOCALAPPDATA%\SuperDownloadManager`: uninstalling removes the install folder, and user data
must survive that. `current\` keeps its path across updates, so everything that points at it
stays valid.

Velopack runs `sdm.exe` with hook arguments; `apps/sdm-service/src/install.rs` handles them
(what `scripts/install-dev.ps1` does for a dev install):

| When | SDM does |
|---|---|
| **Install** | Registers the native-messaging host for Chrome, Edge, Brave, Chromium, Opera, Vivaldi and Firefox (`sdm-host.exe --register`); creates the Start-menu shortcut *Super Download Manager* (`sdm.exe --show`, `sdm.ico`, AppUserModelID `SuperDownloadManager.SDM` so toasts and taskbar pins group with the app); registers the toast identity with the icon. Velopack adds the Settings › Apps entry (with an uninstall command) and starts SDM. |
| **Update** | Refreshes whatever already points at this install (native host, shortcut, toast icon). Nothing the user removed comes back. Autostart keeps working because the path doesn't change. |
| **Uninstall** | Asks a running SDM from this install to quit (download state is saved); unregisters the native host, removes the shortcut and the autostart entry if they point at this install, removes the toast identity. Velopack then deletes the install folder and the Settings › Apps entry. `%LOCALAPPDATA%\SuperDownloadManager` (downloads list, settings, logs) stays. |

Hook output goes to `%LOCALAPPDATA%\SuperDownloadManager\logs\install.log`.

**Dev installs**: `scripts/install-dev.ps1` uses `%LOCALAPPDATA%\Programs\SuperDownloadManager`
and the same native-host registration, shortcut name and autostart entry. Run
`scripts\uninstall-dev.ps1` before installing a packaged build on the same account, or the two
copies will take over each other's browser registration and shortcut.

The portable zip runs no install hook: unzip, run `current\sdm.exe`, and register the browser
integration with `current\sdm-host.exe --register` if you want it.

## Updates

- Setting `update_feed_url` (empty = updates off, the default): where installed copies look
  for new versions. Accepts a web folder holding `releases.win.json` and the packages, a
  GitHub repository URL (its releases must carry the `dist/` files), or a local/network folder.
- Setting `update_auto` (default on): with a feed set, SDM checks 3 minutes after starting and
  then every 6 hours, downloads a new version in the background, shows a toast, and installs
  it the next time SDM starts. A version whose install failed once isn't retried at startup.
- RPC `update.check` → `{ current, version, notes, downloaded, restarting }`; `version` is
  `null` when up to date. `update.apply` downloads the new version, replies, then SDM quits;
  Velopack installs it and starts SDM again (with its window if it was open).
- CLI: `sdm-cli update check`, `sdm-cli update apply`.
- A dev build (not installed by Setup.exe) answers that it can't update itself.

Default feed for new installs: none. To ship one, either set it in the UI's first-run flow or
change `Settings::default()` in `crates/sdm-proto/src/lib.rs` once the hosting is decided.

## Code signing

Unsigned installers trigger SmartScreen ("Windows protected your PC") and some antivirus
heuristics; download managers are flagged more than most. `package.ps1 -Sign` signs **every
exe in the app folder, Update.exe and Setup.exe** through Velopack's bundled `signtool`, then
verifies the signatures. Without `-Sign` nothing is signed and the script says so. Pick one:

| Option | Parameters |
|---|---|
| **Azure Artifact Signing** (formerly Trusted Signing; recommended in ROADMAP §6) | `-Sign -AzureSigningMetadata metadata.json`. The JSON: `{ "Endpoint": "https://<region>.codesigning.azure.net", "CodeSigningAccountName": "...", "CertificateProfileName": "..." }`. Credentials from the environment: `az login`, or `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`, `AZURE_CLIENT_SECRET` for a service principal with the *Artifact Signing Certificate Profile Signer* role. |
| Certificate file (.pfx) | `-Sign -CertFile cert.pfx` with the password in `$env:SDM_CERT_PASSWORD` (or `-CertPassword`). |
| Certificate in the Windows store / hardware token (EV) | `-Sign -CertThumbprint <SHA-1 thumbprint>`. |
| Anything else (jsign, AzureSignTool, a signing server) | `-Sign -SignTemplate "mytool sign {{file}}"`. |

`-TimestampUrl` (default DigiCert's) applies to the certificate options; Azure timestamps
itself. Signatures are timestamped, so they stay valid after the certificate expires.

After the first signed release: submit Setup.exe to
[Microsoft Defender's file submission](https://www.microsoft.com/wdsi/filesubmission) as
"software developer" to speed up SmartScreen reputation (ROADMAP 7.4).

In CI (`release.yml`) signing uses secrets: `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`,
`AZURE_CLIENT_SECRET`, `AZURE_SIGNING_ENDPOINT`, `AZURE_SIGNING_ACCOUNT`,
`AZURE_SIGNING_PROFILE` — or `SIGN_CERT_PFX_BASE64` + `SIGN_CERT_PASSWORD`. With none set the
build is unsigned.

## winget and Scoop

Templates live in `packaging/`:

- `packaging/winget/` — the three winget manifests (version, installer, default locale) for
  `SuperDownloadManager.SDM`, installer type `exe` (Setup.exe, `--silent`), user scope,
  ProductCode `SuperDownloadManager.App` (Velopack's Settings › Apps key).
- `packaging/scoop/sdm.json` — portable zip; no `persist` (data is in `%LOCALAPPDATA%`), `bin`
  shim for `sdm-cli`, a Start-menu shortcut, native-host registration in `post_install`
  and removal in `pre_uninstall`.

Fill them from a packed `dist/`:

```powershell
scripts\update-manifests.ps1 -BaseUrl https://downloads.example.com/sdm/0.7.0
# -> dist\winget\manifests\s\SuperDownloadManager\SDM\0.7.0\*.yaml
# -> dist\scoop\sdm.json
```

`-BaseUrl` is the folder URL the Setup.exe and portable zip will be downloadable from
(e.g. `https://github.com/<you>/<repo>/releases/download/v0.7.0`). The script takes the
version and SHA-256 hashes from `dist/`. Check the winget files with
`winget validate --manifest dist\winget\manifests\s\SuperDownloadManager\SDM\<ver>` and test
with `winget install --manifest <that folder>` on a VM.

Submitting:

- **winget**: open a PR adding the folder to
  [microsoft/winget-pkgs](https://github.com/microsoft/winget-pkgs) (`wingetcreate submit`
  automates it). Microsoft's validation runs the installer, so the release must be public and
  should be signed.
- **Scoop**: either your own bucket (a git repo with `bucket/sdm.json`; users run
  `scoop bucket add sdm <repo url>`), or a PR to the `extras` bucket once SDM is public and
  has some users.

## CI

- `.github/workflows/ci.yml` — every push/PR: on `windows-latest` clippy (`-D warnings`),
  release build, all tests, extension build, binaries uploaded as an artifact; on
  `ubuntu-latest` clippy and tests for the portable crates (engine, core, rules, IPC, media,
  platform, CLI, host). The format check reports but doesn't fail until the tree has been
  through `cargo fmt --all` once.
- `.github/workflows/release.yml` — on a `v*` tag or by hand: package (signed when the
  secrets exist), upload `dist/` as an artifact; optionally a draft GitHub release when the
  repository variable `SDM_GITHUB_RELEASE` is `true`. `SDM_UPDATE_FEED` (variable) points at
  the published feed for delta packages.

Both start working once the repository has a GitHub remote.

## Decisions only you can make

| Decision | Why it matters | Options |
|---|---|---|
| **Where downloads and the update feed live** | The feed URL is baked into users' settings; changing it later needs a release that moves them. | GitHub Releases (free, `update_feed_url` = repo URL), a static host / CDN / S3 / Azure Blob, or Velopack Flow (hosted). |
| **Code-signing account** | Unsigned = SmartScreen warnings, AV false positives, winget reviewers hesitate. | Azure Artifact Signing (identity validation, monthly fee); an OV/EV certificate from a CA. |
| **Default update feed and channel** | Today updates are off until a feed is set. | Ship a default feed in `Settings::default()`; offer a beta channel (`-Channel beta`). |
| **Publisher / package names** | winget id `SuperDownloadManager.SDM`, Velopack id `SuperDownloadManager.App`, Scoop `sdm` are placeholders tied to the working title (ROADMAP §6 "final name"). The Velopack id is the install folder: changing it after release means users reinstall. | Decide before the first public release. |
| **winget / Scoop submission** | Needs a public, ideally signed, release and URLs that won't move. | Submit after the first signed release. |
