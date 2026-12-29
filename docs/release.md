# Releasing

The release pipeline is `.github/workflows/release.yml`. A push of a `v*` tag builds the
Linux and Windows binaries and creates a GitHub release (prerelease for tags with a hyphen,
e.g. `v0.1.0-beta.1`).

## Artifacts

| asset | contents |
|---|---|
| `owb-<ver>-linux-x86_64.tar.gz` (+ `.sha256`) | `owb` (CLI), `owb-gui` (Tauri app), `LICENSE-MIT`, `LICENSE-APACHE`, `README.md` |
| `owb-<ver>-windows-x86_64.zip` (+ `.sha256`) | `owb.exe`, `owb-gui.exe`, the same docs/licenses |

Linux runtime needs: glibc; `libasound2` for `owb play`; WebKitGTK 4.1 + GTK 3
(`libwebkit2gtk-4.1-0`, `libgtk-3-0`, `libayatana-appindicator3-1`, `librsvg2-2`) for
`owb-gui`. Windows needs the WebView2 runtime for `owb-gui.exe` (included on Windows 11 and
most Windows 10 installs).

## Cutting a release

1. Bump the version in three places: `Cargo.toml` (`[workspace.package] version`),
   `app/src-tauri/Cargo.toml`, `app/src-tauri/tauri.conf.json`. Refresh both lock files
   (`cargo check --workspace` and `cd app/src-tauri && cargo check`).
2. Add the release section to `CHANGELOG.md` (`## [v<ver>] - YYYY-MM-DD`) — the release
   workflow uses that section as the release notes.
3. Run the full gate locally:

   ```sh
   cargo fmt --all -- --check
   cargo test --workspace
   cargo run -q -p owb-cli -- selftest
   cargo run -q -p owb-cli --example crt_profile -- --res 256 --reps 1 --quick
   ( cd app/src-tauri && cargo test --no-fail-fast )
   ```

4. Commit, push `main`, wait for CI green.
5. Tag and push:

   ```sh
   git tag -a v<ver> -m "Oscilloscope Workbench v<ver>"
   git push origin v<ver>
   ```

6. Watch the `release` workflow; then verify the release assets:

   ```sh
   gh release view v<ver>
   # download the Linux archive, check selftest + a render:
   gh run download <run-id> -n linux
   tar -xzf owb-<ver>-linux-x86_64.tar.gz && ./owb-<ver>-linux-x86_64/owb selftest
   ```

7. Archive the release notes section and check the release page (title, prerelease flag,
   both archives + sha256 files attached).

## Notes

- The Linux job is pinned to `ubuntu-22.04` on purpose: `ubuntu-latest` (Ubuntu 26.04,
  glibc 2.43) links binaries that only run on that glibc. A 22.04 build needs glibc 2.35,
  which covers Ubuntu 22.04+, Debian 12+ and RHEL 9. If the image is retired, move to
  `ubuntu-24.04` (glibc 2.39) and say so in the CHANGELOG.
- The Linux job runs `owb selftest` + a small render on the built binary before packaging.
- `owb-gui` is built with the Tauri CLI (`tauri build --bundles …`), and `release.yml` ships its
  installers: an NSIS setup `.exe` (Windows, per-user) and a `.deb` + `.AppImage` (Linux) beside
  the portable archives. No binary is code-signed.
- The delete/re-tag of a broken release is done from the Releases page; if a workflow rerun is
  needed, delete the tag and push it again after the fix.
- SHA256 files are attached next to each archive; verify with `sha256sum -c` (Linux) or
  `Get-FileHash` (Windows).
