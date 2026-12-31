# Codoxa against VS Code

```sh
script/bench-vs-vscode --codoxa PATH/TO/codoxa --project DIR \
    --runs 5 --idle 30 --open-files 20 --json bench.json
```

Add `--zed ~/.local/zed.app/libexec/zed-editor` for a third column (the editor
binary itself, not the `zed` launcher). Codoxa is a fork of Zed, so Zed against
Codoxa shows what the fork's additions cost. Zed cannot be handed files on
its command line (it answers "zed is already running" and exits), so
`--open-files` leaves it out of that comparison.

Benchmark a release build: a debug build maps about 400 MB of extra file-backed
pages, which is most of what a debug Codoxa shows over Zed.

For each editor, interleaved (so a drifting machine hits both alike): a fresh
throw-away profile, no installed extensions (VS Code's built-in ones stay on), no telemetry, no updates, the same project.

| Number | What it is |
| --- | --- |
| ready (s) | when the whole process tree went quiet (under 15 % of a core for 4 s): not when a window appeared, because VS Code goes on working long after |
| CPU seconds to get ready | the CPU spent getting there |
| peak / idle memory (PSS) | proportional set size summed over the tree: shared pages split between the processes sharing them, so Electron is not counted ten times |
| idle CPU | average over `--idle` seconds, in percent of one core |
| processes, threads | what the tree is made of |
| opening N files | time to go quiet again, CPU seconds, memory added |

## Use a release build

A debug build of Codoxa is 5 to 10 times slower and larger; the script warns.
The tarball of `script/package-beta-container` holds `bin/codoxa`, a release
build; or `cargo build --release -p zed` (an hour and a lot of memory; use the
container script, which has memory limits).

## Caveats worth writing next to any number you publish

* Codoxa and VS Code are different products: VS Code starts a renderer and
  several hosts even with no extension; Codoxa starts one process. The point of
  the comparison is the cost of that difference, not a race on equal terms.
* "Idle" includes what each does with its window up: VS Code keeps about 10 %
  of a core busy in this environment (rendering through XWayland). Run both on
  the same display server.
* Start-up reads files; the first run after a reboot is slower. The script
  does one warm-up run per editor (`--warmup`).
* Memory depends on the project. Use one large and one small project and say
  which.
* Not measured here, because it needs a person or a camera: typing latency,
  scrolling smoothness, time to first paint. Use `typometer`
  (X11) or a 240 fps phone video of the same keystroke in both; or record with
  the compositor's frame timing.

## What the bridge itself costs

```sh
cargo run --release -p native-osscode-benchmarks --bin lsp_latency
```

(in `../native-osscode-host`) starts the language server with the test
extension and times hover, completion and formatting round trips: the cost
Codoxa adds on top of the extension's own work. VS Code has no equivalent
number; compare an extension's own time instead by timing the same command
through each editor's command palette with a stopwatch.

## Extensions side by side

For the extension's side of the comparison, the *same* extension (Prettier,
ESLint) in both: time to the first diagnostics after opening a file with
errors, and memory of the extension's process (Codoxa: `node` under the
Performance window; VS Code: `Developer: Open Process Explorer`). The corpus
run (`docs/codoxa/TESTING.md`, layer 2) reports the memory of each extension's
runtime and its activation time on the host side.

## Measured (a Laravel project; Linux, release build of Codoxa)

Bare editors, medians of 3 runs after a warm-up (`--open-files 0`):

| | Codoxa | VS Code | Zed |
| --- | --- | --- | --- |
| ready (s) | 1.57 | 8.0 | 1.32 |
| CPU seconds to get ready | 0.91 | 11.7 | 0.91 |
| idle memory (MB PSS) | 296 | 1004 | 267 |
| idle memory (MB RSS) | 306 | 1832 | 299 |
| idle CPU (% of a core) | 0.9 | 2.4 | 0.8 |
| processes | 1 | 12 | 2 |

Codoxa costs about 30 MB over Zed, the bridge's share while no extension runs.

With 20 project files given at start and the language servers already
installed (`--codoxa-data` seeded by a first run), Codoxa idles at 1.67 GB PSS
over 11 processes: 628 MB of that is Zed's own TypeScript server on the
project's `node_modules`, 257 MB the Tailwind server, 242 MB the editor.
VS Code on the same files stayed at about 1.05 GB, but it loads a document and
starts its TypeScript server only for the editor tab in front, so the two
numbers are not like for like; a fair comparison of a working session means
the same files open and focused in both, which this script does not do.

Without the first run's seeding, opening those files makes Zed's engine
download and start five language servers (npm), about 70 CPU seconds and 1.6 GB.
That is Zed's behaviour, not the bridge's.

The memory indicator in Codoxa now shows PSS on Linux (it showed RSS, which
counts shared pages once per process: 2.0 GB where PSS says 1.6 GB).

## What was tried to lower the memory

- **TypeScript defaults** (`crates/languages/src/vtsls.rs`): tsserver capped at
  3 GB instead of 8, no second syntax-only server, no typings installer. On
  the same project with 20 files open: 1667 MB to 1479 MB PSS (the second tsserver and the
  installer were 188 MB). The main tsserver (630 MB) is the project's own size.
  Change them under `lsp.vtsls.settings.typescript` if you want the old behaviour.
- **Extension hosts**: a Node process running `host.js` costs 14 to 17 MB PSS
  when the extension is idle (a bare `node` is 10 MB), and V8 flags
  (`--max-semi-space-size`, `--lite-mode`, `--single-threaded`) change that by
  under 0.1 MB. Starting a host only when its first activation event fires
  would save about 15 MB per extension that never activates, in exchange for a
  rework of how the hub and the language facade reach a host that does not exist
  yet. Not done: the gain does not pay for the risk.
