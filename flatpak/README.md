# Flatpak

`dev.mandre.rquickshare.yml` packages rquickshare as a Flatpak. The
[Flatpak workflow](../.github/workflows/flatpak.yml) builds it on every pull
request and uploads `rquickshare.flatpak` as a workflow artifact.

## Install a CI build

```sh
flatpak install --user flathub org.gnome.Platform//51
flatpak install --user rquickshare.flatpak
flatpak run dev.mandre.rquickshare
```

## Build it yourself

```sh
git submodule update --init flatpak/shared-modules
(cd app/main && pnpm install && pnpm tauri build --no-bundle)
flatpak-builder --user --install --force-clean build-dir \
  flatpak/dev.mandre.rquickshare.yml
```

## How it differs from the .deb and .rpm

- Settings and logs live under `~/.var/app/dev.mandre.rquickshare/` instead of
  `~/.local/share/dev.mandre.rquickshare/`.
- Received files can only be saved under the Downloads folder. A folder
  elsewhere needs `flatpak override --user --filesystem=<folder>
  dev.mandre.rquickshare`.
- **Start at login doesn't work yet.** The autostart plugin writes a `.desktop`
  file outside the sandbox's reach. It has to go through the Background portal
  instead.
- The fixes for BlueZ asking the phone to pair (KNOWN_ISSUES.md, D) are host
  settings and still apply.

## Before this can go to Flathub

- Flathub builds from source inside flatpak-builder, with no network. The Rust
  and pnpm dependencies would have to be listed as sources, generated with
  flatpak-builder-tools (`flatpak-cargo-generator`, `flatpak-node-generator`).
- Flathub checks that the publisher controls the app ID's domain.
  `dev.mandre` isn't ours, so the ID would change (to
  `io.github.asulwer.rquickshare`, for example), and settings would move with it.
