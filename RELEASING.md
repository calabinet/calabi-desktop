# Releasing Calabi Desktop

Maintainer guide for staging desktop installers, signing and verifying build provenance, and creating prepared source archives.

## Release preparation

Build from a clean public product checkout and the pinned core. Windows stages its installer in `dist/release-desktop`; carry the macOS package to the same release workspace and use `scripts/stage-release-installer.sh` to add it.

Update manifests use the existing signing key and desktop channel; the two platforms must be combined before publishing. Set `CALABI_DOWNLOAD_BASE=https://download.calabi.net/desktop` for the official channel, and pass `--platform darwin-universal` when staging the Mac package with the signing key configured. Installer URLs must use the same HTTPS host as the served update manifest. `latest.json` must contain both `windows-x86_64` and `darwin-universal` before the release preview can pass.

```sh
python scripts/products/product.py manifest desktop
```

This records the product version, core version, complete source commits, and installer hashes. Development `--core-tree` overrides are explicitly marked and refused for release metadata. Publishing tags, installers, signatures, and update manifests is a separate release operation.

The native application displays its own version (`apps/client-desktop/VERSION`). The local browser console displays the version of its actual running daemon. Settings list the product and core versions separately.

## Verify release provenance before publishing

From the prepared public build, sign the product manifest with the established release key (kept outside Git), then preview the release:

```powershell
pwsh -NoProfile -File scripts/dev/build.ps1 go run ./scripts/updatekit sign-file --file dist/release-desktop/build-manifest.json --privkey "C:/release-keys/update-private.key" > dist/release-desktop/build-manifest.json.sig
python scripts/products/publish-release.py desktop
```

The preview verifies the manifest signature, installer hashes, product version, fixed core, and complete installer set. `--publish` additionally requires an existing public tag at the recorded product source commit. Release tags and publication are separate operations. Desktop update descriptors retain the established desktop signing key and channel.

## Prepared source archive

From the prepared build, create a source archive for another build machine:

```sh
python scripts/products/product.py archive desktop --destination ../calabi-desktop-source.zip --edge-ca "/absolute/path/to/public-ca.crt"
```

The archive includes only recorded public source inputs, their provenance, and the optional public CA. It works without a Git checkout and refuses development overrides, changed inputs, or private keys. For a formal desktop release, build Windows and macOS from the same selected product source commit; validation installers are separate from release publication.

### macOS offline RDP source cache notes

Offline mode (`CALABI_RDP_OFFLINE=1`) verifies each archive's fixed SHA-256 (`openssl-3.6.5.tar.gz`, `freerdp-3.33.0.tar.xz`) and never downloads. Missing or mismatched archives stop the build and preserve existing files. Without an explicit `CALABI_RDP_DOWNLOAD_DIR`, verified downloads persist in `$HOME/Library/Caches/Calabi/rdp-sources` across builds; scratch SDK builds are separate and cleaned after bundling.
