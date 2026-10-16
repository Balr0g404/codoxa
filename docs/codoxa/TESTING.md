# Testing Codoxa harder

Seven layers, from the cheapest to the most expensive. Each says what it can
catch that the previous ones cannot.

## 1. The automated suites (minutes)

```sh
# Codoxa's own crates
cargo test -p native_vscode_zed -p codoxa_perf
cargo clippy -p native_vscode_zed -p codoxa_perf -p zed --tests

# the host (../native-osscode-host): runtimes, protocol, LSP bridge, compatibility
cargo test --workspace
cargo clippy --workspace --tests
```

These run real Node and Deno processes and real extensions (Prettier, ESLint,
YAML, Catppuccin VSIXs under `fixtures/vsix`). Add a test for every bug that is
reported, *before* the fix, and check it fails without it (comment the fix out
and run it: the suite was built this way, and caught its own mistakes).

## 2. The corpus of real extensions (10 minutes, needs the network once)

```sh
cd ../native-osscode-host
script/fetch-corpus.py                      # ~55 popular extensions from Open VSX
cargo run --release -p native-osscode-benchmarks --bin corpus -- \
    ~/.cache/native-osscode-corpus --json corpus.json
```

One line per extension: compatibility status, API coverage, whether it
activated, how long, how many commands it registered, errors it showed, memory.
The tail lists the APIs that real extensions use and the host does not give,
most wanted first: that is the roadmap. Keep `corpus.json` and compare it
after each change (a regression is an extension that stopped activating).
Edit `benchmarks/corpus.txt` to add the extensions your users have.

The corpus runs *headless*. It says the host gets an extension started, not that
the extension is useful in Codoxa: that is layer 4.

## 3. Hostile inputs (an hour to set up)

* READMEs, glob patterns and manifests come from strangers. Fuzz the pure
  functions: `cargo install cargo-fuzz`, then one target each for
  `readme_html::html_to_markdown`, `native_osscode_languages::glob::Glob`
  and `Manifest::parse`; let them run for an hour. They must never panic, hang
  or allocate without bound.
* Run the pure crates under Miri: `cargo +nightly miri test -p native-osscode-languages`.
* The host already has hostile-extension tests (`fixtures/language-hostile`):
  extend them when an extension in the corpus misbehaves.

## 4. Scenarios by hand (the part no test replaces)

Use `make build && make run PROJECT=../test-prettier` (or a release build) and
walk through this list after every change to the bridge or the extensions UI.
Note the result of each in the issue or the release notes.

| Scenario | Expected |
| --- | --- |
| Extensions menu > VS Code Extensions, search "prettier", install | appears under Installed, runs, no restart |
| Open a `.js` file, save with a format-on-save setting | Prettier formats it |
| Install ESLint, open a file with problems | squiggles, quick fix applies |
| Install Catppuccin, pick the theme | colors change; Settings > Theme lists it |
| Message with buttons (any extension that asks "Reload?") | a dialog with the buttons; the choice reaches the extension |
| Disable then enable an extension | features stop, then return |
| Uninstall an extension | its commands and diagnostics disappear |
| Open the same project in two windows | no duplicated diagnostics, one runtime per extension |
| Kill `node` while an extension runs | Codoxa survives, the extension is reported stopped |
| Open a 50 MB file, a binary file, an empty file | no freeze, no crash |
| Rename or delete the project folder under the editor | no crash |
| Offline: open the Marketplace tab | a clear message, not a hang |

## 5. Soak (hours, unattended)

```sh
script/bench-vs-vscode --only codoxa --codoxa PATH --project DIR --runs 1 --idle 3600
```

Memory (PSS) at the start of the idle hour against the end of it: it should be
flat. Do it with three or four extensions installed, because leaks live in the
bridge (open documents replayed to extensions, diagnostics, output channels).
The performance indicator in the status bar shows the same numbers live.

## 6. Scale

* A large repository (the Linux kernel, a monorepo with 100k files): open it,
  watch memory and CPU in the indicator, run `workspace/symbol` and
  find-in-files.
* `--open-files 200` of `bench-vs-vscode` on that repository.
* Many extensions at once: install thirty from the corpus and look at the
  Performance window (per-process memory and CPU).

## 7. Other machines

The beta is built in a Ubuntu 22.04 container so that it runs on Debian,
Ubuntu and Fedora. Test on each: `script/package-beta-container`, unpack the
tarball in a fresh VM or container, run `bin/codoxa`. Wayland and X11 both
(`WAYLAND_DISPLAY=` unset forces X11). Give beta testers the log location and
ask for the log with every report:

```
~/.local/share/codoxa/logs/Codoxa.log
RUST_BACKTRACE=1 codoxa          # for panics
```

## What each layer would have caught

* the double-click crash (a panic reading an entity being updated): layer 4 and
  a unit test, now both;
* the memory figure that counted every thread as a process: layer 5, by
  comparing the indicator with `ps` or the benchmark;
* README HTML shown raw: layer 4, then fuzzing in layer 3 for what it did to
  hostile input;
* extensions that printed to stdout and corrupted the protocol: layer 2 found
  it in minutes, six extensions at once.
