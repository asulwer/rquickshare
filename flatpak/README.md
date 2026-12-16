# Flatpak

`io.github.asulwer.rquickshare.yml` builds rquickshare from source as a
Flatpak, the way Flathub does: offline, with every crate and npm package listed
as a source. The [Flatpak workflow](../.github/workflows/flatpak.yml) builds it
on every pull request for x86_64 and aarch64, as Flathub does, runs Flathub's
linter on the manifest and the build, and uploads:

- `rquickshare-flatpak-x86_64` and `rquickshare-flatpak-aarch64`, bundles you
  can install;
- `flatpak-sources`, the generated `cargo-sources.json` and `node-sources.json`.

## Install a CI build

```sh
flatpak install --user flathub org.gnome.Platform//51
flatpak install --user rquickshare-x86_64.flatpak  # or -aarch64
flatpak run io.github.asulwer.rquickshare
```

## Build it yourself

The manifest needs the two generated source lists next to it. They come from
[flatpak-builder-tools](https://github.com/flatpak/flatpak-builder-tools); the
workflow's `sources` job has the exact commands, pinned to a commit. Then, from
the repo root:

```sh
git submodule update --init flatpak/shared-modules
flatpak-builder --user --install --force-clean --install-deps-from=flathub \
  flatpak_app flatpak/io.github.asulwer.rquickshare.yml
```

## Submitting to Flathub

Flathub builds from a repo of its own, `flathub/io.github.asulwer.rquickshare`,
which holds the manifest and what it refers to. The first submission is a pull
request to [flathub/flathub](https://github.com/flathub/flathub) on its
`new-pr` branch; see Flathub's
[submission docs](https://docs.flathub.org/docs/for-app-authors/submission).
It contains:

- this manifest, with the `dir` source of the `rquickshare` module replaced by
  the release being published:

  ```yaml
  - type: git
    url: https://github.com/asulwer/rquickshare.git
    tag: v<version>
    commit: <the tag's commit>
  ```

- `cargo-sources.json` and `node-sources.json` from that release's commit (the
  `flatpak-sources` artifact of a workflow run on it);
- the `shared-modules` submodule.

The desktop file, metainfo and icons come from the source tree, so they don't
need copying.

For each new release, add a `<release>` to the metainfo, and in the Flathub repo
update the tag, the commit and the two source lists.

The submitter should be asulwer, or have asulwer's go-ahead. Flathub verifies
`io.github.asulwer` against that GitHub account.

## How it differs from the .deb and .rpm

- The app ID is `io.github.asulwer.rquickshare`. The app's own identifier is
  still `dev.mandre.rquickshare`, so inside the sandbox settings and logs are
  under `~/.var/app/io.github.asulwer.rquickshare/data/dev.mandre.rquickshare/`
  instead of `~/.local/share/dev.mandre.rquickshare/`.
- Received files can only be saved under the Downloads folder. A folder
  elsewhere needs `flatpak override --user --filesystem=<folder>
  io.github.asulwer.rquickshare`.
- **Start at login doesn't work yet.** The autostart plugin writes a `.desktop`
  file outside the sandbox's reach. It has to go through the Background portal
  instead.
- The fixes for BlueZ asking the phone to pair (KNOWN_ISSUES.md, D) are host
  settings and still apply.
