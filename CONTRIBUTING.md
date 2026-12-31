# Contributing to Codoxa

Codoxa is a proof of concept for
[native-osscode-host](https://github.com/Balr0g404/native-osscode-host). Most
improvements belong there:

- an extension that does not start or misbehaves, or a missing VS Code API:
  native-osscode-host;
- how extensions show up in the editor (`crates/native_vscode_zed`): here;
- the editor itself: [Zed](https://github.com/zed-industries/zed), whose
  contribution rules apply there.

Issues and small pull requests are welcome; open an issue before anything larger.
By taking part you agree to the [Code of Conduct](CODE_OF_CONDUCT.md).
Contributions are accepted under the license of the files they change
(GPL-3.0-or-later for most).

Before a pull request:

```sh
cargo fmt -p native_vscode_zed -p codoxa_perf -- --check
make check
make test
```

To change Codoxa and the host together, `make unpin-host` builds against the
sibling checkout. Before committing, push the host's change, run `make pin-host`
(it pins the checkout's current revision), then `make check` and commit the
refreshed `Cargo.lock` too.

Report security problems privately, through **Security > Report a vulnerability**
on the repository concerned.
