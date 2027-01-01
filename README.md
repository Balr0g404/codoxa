# Codoxa

**A proof of concept: a native Rust editor that runs VS Code extensions.**

Codoxa is a fork of [Zed](https://github.com/zed-industries/zed) that embeds
[native-osscode-host](https://github.com/Balr0g404/native-osscode-host), a Rust
library that runs VS Code extensions without Electron or VS Code. It exists to
show how an editor plugs that library in. If you want to add VS Code extensions
to *your* editor, start with the library, and read this repository as a worked
example.

It is not a product: expect rough edges, no support promise, and no regular
releases. Codoxa is not affiliated with Zed Industries, Inc. ("Zed" is their
trademark) or with Microsoft ("Visual Studio Code" and "VS Code" are theirs).

> **Extensions are not sandboxed**: they run with your full user rights, as in
> VS Code. Install only those you trust.

## What works

- Searching, installing, updating, disabling and removing extensions from
  [Open VSX](https://open-vsx.org), in a view like VS Code's.
- Extension commands in the command palette, and key bindings for them.
- Color themes of extensions.
- Formatting, completion, hover and diagnostics from extensions (Prettier,
  ESLint...), served to every language over LSP.
- The questions extensions ask: messages with buttons, input boxes, quick picks,
  file dialogs, the clipboard, links.
- What extensions draw over the text: colors, text before and after a range,
  icons in the gutter. Borders, scroll bar marks and hover messages are not
  drawn.
- The active editor and its cursors: extensions read them and move them.

Extensions that need a webview, a tree view or a debugger do not work. The
library's README says what the host itself supports.

## How it plugs in

Codoxa's own code is mostly one crate,
[`crates/native_vscode_zed`](crates/native_vscode_zed/src):

| File | What it shows |
| --- | --- |
| `native_vscode_zed.rs` | Starting the host, implementing its `EditorHost` traits, commands in the palette |
| `bridge.rs` | Serving extensions' language features to the editor as a language server |
| `prompts.rs` | Answering the questions extensions ask |
| `decorations.rs` | Drawing what extensions put over the text |
| `editors.rs` | Telling extensions which editor is active and where its cursors are |
| `themes.rs` | Turning extensions' themes into the editor's |
| `format.rs` | Formatting with an extension's formatter |
| `install_modal.rs`, `registry_http.rs` | Finding and downloading extensions from Open VSX |
| `extensions_page.rs`, `manage.rs`, `readme_html.rs` | The extensions view |

`crates/codoxa_perf` adds the processor and memory indicator of the status bar.

## Build and run it

Developed and tested on Linux. You need `rustup` (the toolchain is pinned in
`rust-toolchain.toml`), Node.js 22.15 or newer, the system packages that
`script/linux` installs, and a lot of memory: compiling can take 20 GB (where
systemd is available the Makefile caps it at 24 GB; see `BUILD_MAX` and `JOBS`).

```sh
git clone https://github.com/Balr0g404/native-osscode-host
git clone https://github.com/Balr0g404/codoxa
cd codoxa
git -C ../native-osscode-host checkout "$(make -s host-rev)"   # the pinned revision
script/linux      # system packages
make run          # build, install a demo extension, start
```

`native-osscode-host` is cloned next to Codoxa for the JavaScript runtimes and
the language server relay used at run time; the Rust code itself comes from the
revision pinned in `crates/native_vscode_zed/Cargo.toml`, so both should be at the
same revision. In the command palette,
try `Hello World: Say Hello`, then `vscode: install extension`.

`make help` lists the other targets. `make run` keeps its data in
`~/.local/share/codoxa-dev`. See also [testing](docs/codoxa/TESTING.md) and
[benchmarks against VS Code and Zed](docs/codoxa/BENCHMARK.md).

## What is left of Zed's services

Telemetry, crash reports and automatic updates of the editor are off by default,
because their servers are Zed Industries'. The rest of Zed's network behaviour is
unchanged, and some of it happens without you asking:

- at every start, Zed's extension store (`api.zed.dev`) is asked for updates of
  the installed Zed extensions, which sends their identifiers; the first start
  also installs Zed's HTML extension from it (`"auto_install_extensions"`);
- at start, the list of agents is fetched from `cdn.agentclientprotocol.com`,
  unless `"disable_ai"` is `true`;
- opening a file can download its language server (npm, GitHub...);
- working over SSH downloads Zed's remote server.

Signing in, collaboration and hosted AI are Zed's services and not part of
Codoxa: do not sign in.

Some icons and packaging files (Windows, macOS, Flatpak, `script/install.sh`)
are still Zed's too. Only `script/package-beta` makes Codoxa packages.

## Staying close to upstream

Product names (the name Codoxa, environment variables `CODOXA_*`, the `codoxa://`
scheme, `.codoxa/`, application identifiers) were changed by
`script/rename-to-codoxa.py`. Internal names (crates such as `zed_actions`,
Rust identifiers, action namespaces) are Zed's, so that merging upstream stays
possible. After a merge, run the script again.

`main` holds Codoxa: Zed at revision
[`a84689073d`](https://github.com/zed-industries/zed/commit/a84689073d296dfd39987bc7dd478e43ef76d83a)
(3 October 2026), modified since by Codoxa's own commits.

`docs/src` is Zed's documentation with the product name replaced by the script:
where it speaks of "our" servers, accounts or services, it means Zed's.
`legal/` is Zed Industries' terms and privacy policy, unchanged; they do not apply
to Codoxa. `tooling/xtask` still contains the generator for Zed's GitHub
workflows, which this repository does not use.

## Licensing

Codoxa source code is licensed primarily under GPL-3.0-or-later, with
Apache-2.0 components where marked (`LICENSE-GPL`, `LICENSE-APACHE`). The
copyright of Zed Industries, Inc. on the code it wrote is kept, as the licenses
require. `native-osscode-host` is MIT OR Apache-2.0.

License information for third-party dependencies is generated with
[`cargo-about`](https://github.com/EmbarkStudios/cargo-about); see
`script/licenses/` and `script/check-licenses`.
