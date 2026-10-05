# Codoxa @VERSION@ (beta)

Codoxa is an editor forked from Zed that runs VS Code extensions: themes,
formatters (Prettier), language features, installed from Open VSX.

## What you need

- Linux x86_64 with a recent graphics stack (Vulkan or OpenGL, Wayland or X11).
- **Node.js 20 or newer on your PATH** (`node --version`): VS Code extensions run in it.

## Start it

```sh
tar xzf codoxa-*-linux-x86_64.tar.gz
cd codoxa-*-linux-x86_64
./bin/codoxa /path/to/a/small/project
```

Codoxa keeps its data in `~/.local/share/codoxa` (never in Zed's folders). To
try it without touching that, add `--user-data-dir /tmp/codoxa-test`.

## Try the VS Code part

Open the command palette (`ctrl-shift-p`):

- `vscode: install extension` — search Open VSX and install (try Catppuccin, Prettier).
- `vscode: manage extensions` — enable, disable, uninstall.
- `vscode: format document` — formats with an installed formatter.
- Themes of installed extensions appear in the theme selector.

Language features of extensions (formatting, completion, hover, diagnostics)
are also served to every language as a language server named `vscode-extensions`.

## Known limits

- Zed's cloud features (sign in, collaboration, hosted AI) are Zed Industries'
  services and are not part of Codoxa: do not sign in.
- Updates are manual: download the next build from the GitHub releases page.
- Extensions that need a webview, a tree view or a debugger do not work.
- Large projects: language servers (rust-analyzer…) can use a lot of memory.

## Reporting a problem

Open an issue on the GitHub repository with: what you did, what you expected,
the version above, and the end of `~/.local/share/codoxa/logs/Codoxa.log`.
