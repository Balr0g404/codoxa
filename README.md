# Codoxa

Codoxa is a native code editor, written in Rust, that runs VS Code extensions
installed from [Open VSX](https://open-vsx.org). It is a fork of
[Zed](https://github.com/zed-industries/zed), and keeps its GPU-rendered
interface (GPUI) and its editing core.

Codoxa is not affiliated with Zed Industries, Inc. "Zed" is their trademark.

## Status

Early. Under way:

- **VS Code extensions**: installed from Open VSX (`vscode: install extension`
  in the command palette), started in a JS runtime, their commands listed in the
  command palette and their messages shown as toasts. Themes, languages,
  formatting, diagnostics and the rest of the VS Code API are not applied yet.
  The bridge is [native-osscode-host](https://github.com/Balr0g404/native-osscode-host),
  an editor-independent project; the glue is `crates/native_vscode_zed`.
- **Everything else** is Zed as of the upstream revision this fork was last
  merged with. Cloud services of Zed (accounts, collaboration, hosted AI,
  extensions store, updates, telemetry) are not part of Codoxa and are being
  disconnected.

## Running it

You need the Rust toolchain pinned in `rust-toolchain.toml`, the system packages
`script/linux` installs, `node`, and a checkout of `native-osscode-host` next to
this one (`../native-osscode-host`).

```sh
make run          # build, install the demo extension, start with its own data directory
make help         # the other targets
```

`make run` keeps its data in `~/.local/share/codoxa-dev`. The project folder
read by the editor is `.codoxa/`.

## Staying close to upstream

Product names (the name Codoxa, environment variables `CODOXA_*`, the `codoxa://`
scheme, `.codoxa/`, application identifiers) were changed by
`script/rename-to-codoxa.py`. Internal names (crates such as `zed_actions`,
Rust identifiers, action namespaces) are Zed's, so that merging upstream stays
possible. After a merge, run the script again.

Two branches matter: `main` follows `upstream/main` (`git fetch upstream`);
Codoxa's own work is done on branches off it.

## Licensing

Codoxa source code is licensed primarily under GPL-3.0-or-later, with
Apache-2.0 components where marked (`LICENSE-GPL`, `LICENSE-APACHE`). The
copyright of Zed Industries, Inc. on the code it wrote is kept, as the licenses
require. `native-osscode-host` is MIT OR Apache-2.0.

License information for third-party dependencies is generated with
[`cargo-about`](https://github.com/EmbarkStudios/cargo-about); see
`script/licenses/` and `script/check-licenses`.
