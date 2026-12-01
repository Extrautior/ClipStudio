# Security policy

## Reporting a vulnerability

Please report security issues privately through GitHub's **Security → Report a vulnerability** (GitHub Security Advisories) on this repository. Do not open a public issue for a vulnerability before a fix is available.

Include the affected version, a description of the issue, and steps to reproduce. Please give us a reasonable window to investigate and release a fix before public disclosure.

## Supported versions

Security fixes are provided for the latest 1.x release. Older prerelease builds are not supported.

## Security model

Clip Studio is a local Windows desktop application. It has no accounts and no telemetry. The only network traffic is the update check/download and the Fireshare upload you configure yourself.

### Fireshare uploads

- You supply the server. Clip Studio does not ship with, or default to, any third-party Fireshare instance.
- The server origin must be HTTPS. Redirects are disabled, and the bearer token is never forwarded to another origin.
- The upload token is stored in Windows Credential Manager, scoped to the server, and is never written to settings JSON, logs, command arguments, screenshots or query strings. Tokens are redacted in error output.
- Full share links are built only from the configured origin or the canonical domain the server advertises.

### Media tools

- Clip Studio does not bundle FFmpeg, FFprobe or mpv.
- On first use it asks for consent, then downloads the exact pinned archives over HTTPS from the official publishers (gyan.dev and shinchiro), verifies the archive SHA-256, extracts only the required executables and licenses, and verifies each executable's SHA-256 before placing it in `media\`.
- You may instead point Clip Studio at an existing folder containing the exact pinned binaries.
- Media processes are launched with argument arrays, never shell strings. Original recordings are opened read-only.

### Exports and data

- Outputs are written to a temporary sibling file and renamed only after FFprobe validation succeeds.
- Library, drafts and upload queue state are stored locally under `%LOCALAPPDATA%\NoiseToggle\ClipStudio`.
- Cache cleanup is restricted to cache-owned files and never traverses recording or export folders.

### Automatic updates

- Update metadata and packages are fetched over HTTPS only, with no tokens.
- `update-manifest.json` is verified against an embedded Ed25519 public key (`update-manifest.json.sig`) before parsing.
- The manifest app id, repository, version, schema and x64 architecture are checked; equal or lower versions are refused (downgrade protection).
- Downloads are restricted to GitHub hosts; size and SHA-256 are enforced while streaming and re-checked before launch.
- Installation is deferred while an export or upload is running or there are unsaved changes.

## Code signing

The Windows binaries are **not Authenticode-signed**. Windows SmartScreen may warn that the publisher is unknown. This is expected. Release integrity is protected by the signed update manifest and the published `SHA256SUMS.txt`; verify the latter to confirm a download.

## Out of scope

- Warnings caused solely by the absence of Authenticode signing.
- Vulnerabilities in FFmpeg or mpv themselves; report those to their publishers.
- Data you deliberately send to a Fireshare server you configured.
