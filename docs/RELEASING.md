# Releasing Clip Studio

Releases are built and published by GitHub Actions from an annotated version tag. Do not build or upload release assets by hand.

## Prerequisites

- Write access to `Extrautior/ClipStudio`.
- The `UPDATE_SIGNING_KEY` repository secret is set to the base64-encoded 32-byte Ed25519 seed for the Clip Studio update key. The matching public key is embedded in `crates/noisetoggle-clip-studio/src/update_key.rs`. This key pair is separate from NoiseToggle's. Never commit a private key.
- The matching public key must already be in the source being tagged.

## Release checklist

1. **Bump the version.** Edit `[workspace.package] version` in the root `Cargo.toml` (for example `1.0.0`).
2. **Update `CHANGELOG.md`.** Move the entry from Unreleased into the new version with the date.
3. **Verify.** Run the release gate locally (`cargo test -p noisetoggle-clip-studio`, clippy as configured by CI). CI repeats it.
4. **Commit.** Use the project's normal commit identity. Do not credit an assistant in the commit.
5. **Tag and push.**
   ```powershell
   git tag -a v1.0.0 -m "NoiseToggle Clip Studio 1.0.0"
   git push origin main
   git push origin v1.0.0
   ```
   Tags must be `vX.Y.Z` with no prerelease or build metadata; the updater rejects those.
6. **Wait for the workflow.** GitHub Actions builds the executable and installer, computes SHA-256 values, generates `update-manifest.json`, signs it into `update-manifest.json.sig` with `UPDATE_SIGNING_KEY`, and publishes the release.
7. **Verify the published release.**
   - Assets present and correctly named:
     - `NoiseToggleClipStudio-1.0.0-x64-Setup.exe` (standalone installer and update package)
     - `NoiseToggleClipStudio-1.0.0-x64.exe` (raw executable)
     - `update-manifest.json`, `update-manifest.json.sig`
     - `SHA256SUMS.txt`
   - The manifest names `"app": "clip-studio"`, `"repository": "Extrautior/ClipStudio"`, `"version": "1.0.0"`, `"tag": "v1.0.0"`.
   - The signature verifies against the embedded public key.
   - The release is not a draft and not marked prerelease.
   - The installer does **not** contain FFmpeg/FFprobe/mpv; the media runtime is downloaded on first use.

## Media licensing gate

Before tagging, confirm:

- No third-party media binary is embedded in the installer or committed to the repository.
- The pinned FFmpeg/mpv versions, publisher URLs, archive SHA-256 and runtime SHA-256 in `docs/clip-studio-media/` (or the build pins file) still match the publishers' current artifacts.
- The in-app consent panel lists the component names, versions, publisher URLs, hashes and licenses.

## If a release is wrong

- Delete the release and the tag, fix the source, bump to a new patch version, and release again. Do not move a published tag.
- If the signing key is suspected to be exposed, rotate the key pair and ship the new public key in a release before publishing updates signed with it.

## Versioning

- `MAJOR.MINOR.PATCH`.
- The updater only offers versions strictly greater than the installed one.
- The in-app updater ignores prereleases and drafts.
