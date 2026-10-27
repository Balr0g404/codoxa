# Codoxa @VERSION@ (beta)

Codoxa is an editor forked from Zed that runs VS Code extensions: themes,
formatters (Prettier), language features, installed from Open VSX.

## What you need

- Linux x86_64 with glibc 2.35 or newer: Ubuntu 22.04 and later, Debian 12 and
  later, Fedora 36 and later (`ldd --version` shows the glibc).
- A recent graphics stack (Vulkan or OpenGL, Wayland or X11). On Fedora:
  `sudo dnf install vulkan-loader mesa-vulkan-drivers libxkbcommon-x11 alsa-lib`;
  on Debian or Ubuntu: `sudo apt install libvulkan1 mesa-vulkan-drivers libxkbcommon-x11-0 libasound2`.
- **Node.js 20 or newer on your PATH** (`node --version`): VS Code extensions run in it
  (`sudo dnf install nodejs`, or `sudo apt install nodejs` if your release has 20+).

## Start it

```sh
tar xzf codoxa-*-linux-x86_64.tar.gz
cd codoxa-*-linux-x86_64
./install.sh          # installs into ~/.local and adds `codoxa` to ~/.local/bin
codoxa /path/to/a/small/project
```

The installer also adds Codoxa to your applications menu and warns about missing
libraries or Node.js. `./install.sh --uninstall` removes it. To try Codoxa
without installing, run `./bin/codoxa /path/to/a/small/project` from this folder.

Codoxa keeps its data in `~/.local/share/codoxa` (never in Zed's folders). To
try it without touching that, add `--user-data-dir /tmp/codoxa-test`.

## Try the VS Code part

Open the command palette (`ctrl-shift-p`):

- `vscode: install extension` — search Open VSX and install (try Catppuccin, Prettier).
- `vscode: manage extensions` — the extensions view (a tab, like VS Code's): search,
  Installed and Marketplace lists, and each extension's page with its README,
  features, changelog and how it runs here, with Install, Update, Enable,
  Disable and Uninstall buttons. `vscode: open marketplace` opens it on Open VSX.
- `vscode: format document` — formats with an installed formatter.
- Themes of installed extensions appear in the theme selector.

Language features of extensions (formatting, completion, hover, diagnostics)
are also served to every language as a language server named `vscode-extensions`.

## Performance indicator

The status bar shows the processor and memory used by Codoxa and everything it
runs (extension runtimes, language servers). Click it for the list, process by
process. Hide it with `"status_bar": { "performance_button": false }`.

## Look

A first start uses the Codoxa Dark or Light theme (the system's choice). The
One and Ayu themes are still in the theme selector.

## Known limits

- Zed's cloud features (sign in, collaboration, hosted AI) are Zed Industries'
  services and are not part of Codoxa: do not sign in.
- Updates are manual: download the next build from the GitHub releases page.
- Extensions that need a webview, a tree view or a debugger do not work.
- Large projects: language servers (rust-analyzer…) can use a lot of memory.

## Reporting a problem

Open an issue on the GitHub repository with: what you did, what you expected,
the version above, and the end of `~/.local/share/codoxa/logs/Codoxa.log`.
