# Flatpak

rquickshare is packaged for Flathub as `io.github.asulwer.rquickshare`. The
manifest and everything else needed to build it live in the Flathub repo,
[flathub/io.github.asulwer.rquickshare](https://github.com/flathub/io.github.asulwer.rquickshare).
Build and test the Flatpak from there.

Flathub requires these two files to live upstream, and the Flathub build
installs them from this repo:

- `io.github.asulwer.rquickshare.desktop`, the launcher;
- `io.github.asulwer.rquickshare.metainfo.xml`, the app's listing on Flathub.
  Nobody adds releases to it by hand: the Flathub build stamps its version
  with `scripts/bump.mjs`, which also adds that version's `<release>`.

## How the Flatpak differs from the .deb and .rpm

- Settings and logs are under
  `~/.var/app/io.github.asulwer.rquickshare/data/dev.mandre.rquickshare/`
  instead of `~/.local/share/dev.mandre.rquickshare/`.
- Received files can only be saved under the Downloads folder. A folder
  elsewhere needs `flatpak override --user --filesystem=<folder>
  io.github.asulwer.rquickshare`.
- The fixes for BlueZ asking the phone to pair (KNOWN_ISSUES.md, D) are host
  settings and still apply.
