#!/usr/bin/env python3
"""Renames the product identity from Zed to Codoxa.

    script/rename-to-codoxa.py --dry-run    # counts and a sample of changes
    script/rename-to-codoxa.py              # applies them

Only what a person or the system sees changes: the product name, the
environment variables, the URL scheme, the project folder, the application
identifiers. Internal names (crate names such as `zed_actions`, Rust module
paths, the `zed_extension_api` crate that third-party extensions import) stay,
as do the references to Zed Industries and its services (zed.dev,
github.com/zed-industries, copyright lines), which the license requires or
which are removed separately.

The script is idempotent and meant to be run again after merging upstream
Zed, whose new text says "Zed" again.
"""
import argparse
import os
import re
import subprocess
import sys

# Never touched: licenses, third-party text, binary assets, build output.
SKIP_DIRS = ("legal/", "docs/theme/", "script/licenses/", "assets/fonts/", ".cloudflare/",
             ".factory/", ".wezel/", ".agents/")
SKIP_FILES = ("Cargo.lock", "flake.lock", "script/rename-to-codoxa.py", "README.md")
SKIP_PARTS = ("LICENSE", "THIRD_PARTY", "NOTICE", "licenses.md", "CODE_OF_CONDUCT")
TEXT_SUFFIXES = {".rs", ".toml", ".md", ".json", ".jsonc", ".yml", ".yaml", ".sh", ".ps1", ".in", ".txt",
                 ".xml", ".desktop", ".nix", ".html", ".css", ".js", ".ts", ".scm", ".wit", ".proto", ".svg",
                 ".plist", ".cfg", ".conf", ".mdc", ".py", ".bat", ".iss", ".wxs", ".rc", ".h", ".c", ".cpp",
                 ".m", ".swift", ".kdl", ".snap", ".service", ""}

# Kept as written: replaced by a placeholder while the rules run.
PROTECTED = [
    "Zed Industries", "zed-industries", "zed.dev", "zed_extension_api", "zed:extension",
    "Zed Technologies", "zed-extension", "ZED_DBT", "ZED_EXTENSION_CLI_SHA", "Zed-Industries",
    "Zed Plex", "ZedIndustries.Zed", "ZED_VERSION", "ZED_CHANNEL", "Adapted from Zed", "colliding with Zed's user data", "dev.zed.Zed", "zed-github-account-legacy",
]
# Lines that are about somebody else's service or file, left whole.
SKIP_LINES = ("amplitude.com", "Copyright", "copyright")

RULES = [
    (re.compile(r"(?<!(?<!\$)\{)\bZED_"), "CODOXA_"),                       # environment variables, constants
    (re.compile(r"zed://"), "codoxa://"),                     # URL scheme
    (re.compile(r"(?<![\w])\.zed(?![\w])"), ".codoxa"),       # the project folder
    (re.compile(r"dev\.zed\b"), "dev.codoxa"),                # application identifiers
    (re.compile(r"(?<=config/)zed\b"), "codoxa"),             # ~/.config/zed
    (re.compile(r"(?<=share/)zed\b"), "codoxa"),              # ~/.local/share/zed
    (re.compile(r"(?<=cache/)zed\b"), "codoxa"),
    (re.compile(r"(?<=state/)zed\b"), "codoxa"),
    (re.compile(r"(?<=XDG_CONFIG_HOME/)zed\b|(?<=XDG_DATA_HOME/)zed\b"), "codoxa"),
    (re.compile(r"(?<!(?<!\$)\{)\bZed\b"), "Codoxa"),                       # the name in text
]


def tracked_files():
    out = subprocess.check_output(["git", "ls-files", "-z"]).decode()
    return [path for path in out.split("\0") if path]


def eligible(path):
    if path.startswith(SKIP_DIRS) or path in SKIP_FILES:
        return False
    name = os.path.basename(path)
    if any(part in name for part in SKIP_PARTS):
        return False
    return os.path.splitext(path)[1].lower() in TEXT_SUFFIXES and os.path.isfile(path) and not os.path.islink(path)


def rust_text_spans(source):
    """The (start, end) offsets of the string literals and comments of Rust
    `source`: the only places where words are renamed in code. An identifier
    such as the variant `Provider::Zed` is code, and so is the string it
    serializes to."""
    spans = []
    i, n = 0, len(source)
    while i < n:
        c = source[i]
        nxt = source[i + 1] if i + 1 < n else ""
        if c == "/" and nxt == "/":
            j = source.find("\n", i)
            j = n if j == -1 else j
            spans.append((i, j))
            i = j
        elif c == "/" and nxt == "*":
            depth, j = 1, i + 2
            while j < n and depth:
                if source.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif source.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            spans.append((i, j))
            i = j
        elif c in "rbc" and re.match(r'(?:br|r|b|c|cr)#*"', source[i:i + 10]) and re.match(r'(?:br|r|cr)#*"', source[i:i + 10]) and (i == 0 or not (source[i - 1].isalnum() or source[i - 1] == "_")):
            prefix = re.match(r"(?:br|r|cr)(#*)\"", source[i:i + 10])
            hashes = prefix.group(1)
            terminator = '"' + hashes
            j = source.find(terminator, i + prefix.end())
            j = n if j == -1 else j + len(terminator)
            spans.append((i, j))
            i = j
        elif c == "r" and re.match(r'r#*"', source[i:i + 8]) and (i == 0 or not (source[i - 1].isalnum() or source[i - 1] == "_")):
            hashes = re.match(r"r(#*)\"", source[i:]).group(1)
            terminator = '"' + hashes
            j = source.find(terminator, i + 2 + len(hashes))
            j = n if j == -1 else j + len(terminator)
            spans.append((i, j))
            i = j
        elif c == '"':
            j = i + 1
            while j < n and source[j] != '"':
                j += 2 if source[j] == "\\" else 1
            spans.append((i, min(j + 1, n)))
            i = j + 1
        elif c == "'":
            # A char literal ('"', '\\n'), not a lifetime ('a).
            match = re.match(r"'(\\.[^']*|[^\\'])'", source[i:i + 12])
            i += len(match.group(0)) if match else 1
        else:
            i += 1
    return spans


def convert_text(text, rust):
    """`text` with the rules applied: everywhere, or for Rust only inside its
    strings and comments."""
    if not rust:
        return "".join(convert(line) for line in text.splitlines(keepends=True))
    pieces, last = [], 0
    for start, end in rust_text_spans(text):
        pieces.append(text[last:start])
        pieces.append("".join(convert(line) for line in text[start:end].splitlines(keepends=True)))
        last = end
    pieces.append(text[last:])
    return "".join(pieces)


def convert(line):
    if any(skip in line for skip in SKIP_LINES):
        return line
    placeholders = {}
    for index, text in enumerate(PROTECTED):
        key = f"\x00{index}\x00"
        if text in line:
            line = line.replace(text, key)
            placeholders[key] = text
    for pattern, replacement in RULES:
        line = pattern.sub(replacement, line)
    for key, text in placeholders.items():
        line = line.replace(key, text)
    return line


# Exact edits the rules cannot express: (file, old, new). Skipped when `old`
# is absent, so the script can run again.
EDITS = [
    ("crates/zed/Cargo.toml", '[[bin]]\nname = "zed"', '[[bin]]\nname = "codoxa"'),
    ("crates/zed/Cargo.toml", 'default-run = "zed"', 'default-run = "codoxa"'),
    ("crates/cli/src/main.rs", 'name = "zed",', 'name = "codoxa",'),
    ("crates/cli/src/main.rs", 'flatpak_dir.join("bin").join("zed")', 'flatpak_dir.join("bin").join("codoxa")'),
    ("crates/cli/src/main.rs", 'OsString::from("zed")', 'OsString::from("codoxa")'),
    ("crates/zed/src/main.rs", '#[command(name = "zed", disable_version_flag = true', '#[command(name = "codoxa", disable_version_flag = true'),
    ("crates/zed/src/main.rs", 'binary: "zed".to_string(),', 'binary: "codoxa".to_string(),'),
    ("Makefile", "ZED := target/debug/zed", "ZED := target/debug/codoxa"),
    # The base keymap is a setting whose value is the variant's name: the
    # value in assets/settings/default.json becomes "Codoxa" with the rest.
    ("crates/settings/src/base_keymap_setting.rs", "    #[default]\n    Zed,", "    #[default]\n    Codoxa,"),
    ("crates/settings_content/src/settings_content.rs", "    #[default]\n    Zed,\n    VSCode,", "    #[default]\n    Codoxa,\n    VSCode,"),
    ("crates/settings/src/base_keymap_setting.rs", "Self::Zed", "Self::Codoxa"),
    # The URL scheme the application registers, as code compares it.
    ("crates/client/src/client.rs", 'pub const ZED_URL_SCHEME: &str = "zed";', 'pub const ZED_URL_SCHEME: &str = "codoxa";'),
    ("crates/acp_thread/src/mention.rs", '            "zed" => {', '            "codoxa" => {'),
    ("crates/agent_skills/agent_skills.rs", 'const SKILL_SHARE_LINK_SCHEME: &str = "zed";', 'const SKILL_SHARE_LINK_SCHEME: &str = "codoxa";'),
    # The URL scheme as the operating system registers it.
    ("crates/zed/Cargo.toml", 'osx_url_schemes = ["zed"]', 'osx_url_schemes = ["codoxa"]'),
    ("crates/zed/resources/zed.desktop.in", "x-scheme-handler/zed;", "x-scheme-handler/codoxa;"),
    ("crates/zed/resources/windows/zed.iss", 'Software\\Classes\\zed', 'Software\\Classes\\codoxa'),
    ("crates/zed/resources/windows/zed.iss", 'ValueData: "URL:zed Protocol"', 'ValueData: "URL:codoxa Protocol"'),
    ("crates/gpui_windows/src/util.rs", 'format!("zed:url={}", url)', 'format!("codoxa:url={}", url)'),
    # The binary, where it is looked up or installed.
    ("crates/cli/src/main.rs", '"../lib/zed/zed-editor", "./zed"]', '"../lib/zed/zed-editor", "./codoxa"]'),
    ("crates/cli/src/main.rs", '"./zed.exe"]', '"./codoxa.exe"]'),
    ("crates/cli/src/main.rs", 'Contents/MacOS/zed"', 'Contents/MacOS/codoxa"'),
    ("crates/install_cli/src/install_cli_binary.rs", '"/usr/local/bin/zed"', '"/usr/local/bin/codoxa"'),
    ("script/bundle-mac", 'Contents/MacOS/zed"', 'Contents/MacOS/codoxa"'),
    ("script/bundle-mac", '${target_dir}/zed "${app_path}', '${target_dir}/codoxa "${app_path}'),
    ("script/bundle-linux", 'release/zed \\', 'release/codoxa \\'),
    ("script/bundle-linux", 'release/zed"', 'release/codoxa"'),
    ("script/bundle-linux", 'release/zed.dbg"', 'release/codoxa.dbg"'),
    ("script/bundle-linux", 'release/zed |', 'release/codoxa |'),
    ("script/zed-local", 'zedBinary = "target/release/zed";', 'zedBinary = "target/release/codoxa";'),
    ("script/zed-local", 'Contents/MacOS/zed"', 'Contents/MacOS/codoxa"'),
    ("docs/src/macos.md", "rm /usr/local/bin/zed", "rm /usr/local/bin/codoxa"),
    ("docs/src/reference/cli.md", "the `zed` CLI to `/usr/local/bin/zed`", "the `codoxa` CLI to `/usr/local/bin/codoxa`"),
    # The settings file patterns follow the folder name.
    ("assets/settings/default.json", "{zed,Codoxa}", "{codoxa,Codoxa}"),
    # Names that outside services and stored settings still know.
    ("crates/gpui/src/text_system.rs", '".ZedSans" | "Codoxa Plex Sans"', '".ZedSans" | "Zed Plex Sans" | "Codoxa Plex Sans"'),
    ("crates/gpui/src/text_system.rs", '".ZedMono" | "Codoxa Plex Mono"', '".ZedMono" | "Zed Plex Mono" | "Codoxa Plex Mono"'),
    ("docs/src/installation.md", "| CODOXA_VERSION=", "| ZED_VERSION="),
    ("docs/src/installation.md", "| CODOXA_CHANNEL=", "| ZED_CHANNEL="),
    # The collab server reads its configuration with envy, which takes the
    # variable names from the field names.
    ("crates/collab/src/lib.rs", "\n    pub zed_environment: Arc<str>,", '\n    #[serde(rename = "codoxa_environment")]\n    pub zed_environment: Arc<str>,'),
    ("crates/collab/src/lib.rs", "\n    pub zed_cloud_internal_api_key: String,", '\n    #[serde(rename = "codoxa_cloud_internal_api_key")]\n    pub zed_cloud_internal_api_key: String,'),
    ("crates/collab/src/lib.rs", "\n    pub zed_client_checksum_seed: Option<String>,", '\n    #[serde(rename = "codoxa_client_checksum_seed")]\n    pub zed_client_checksum_seed: Option<String>,'),
    # The binary cargo builds, in the packaging and debugging scripts.
    ("script/bundle-mac", '${target_dir}/zed" 2>', '${target_dir}/codoxa" 2>'),
    ("script/bundle-mac", "zed.dwarf", "codoxa.dwarf"),
    ("script/bundle-mac", '${target_dir}/zed"', '${target_dir}/codoxa"'),
    ("script/bundle-windows.ps1", "$CargoOutDir\\zed.exe", "$CargoOutDir\\codoxa.exe"),
    ("script/bundle-windows.ps1", "$CargoOutDir\\zed.pdb", "$CargoOutDir\\codoxa.pdb"),
    ("script/bundle-windows.ps1", "ZedIndustries.Zed_1.0.0.0", "ZedIndustries.Codoxa_1.0.0.0"),
    ("script/debug-cli", "debug/zed ", "debug/codoxa "),
    ("script/zed-local", 'zedBinary = "target/debug/zed";', 'zedBinary = "target/debug/codoxa";'),
    ("nix/build.nix", "cp $TARGET_DIR/zed ", "cp $TARGET_DIR/codoxa "),
    # The package id in the winget catalogue is Zed Industries'.
    ("docs/src/windows.md", "ZedIndustries.Codoxa", "ZedIndustries.Zed"),
    ("docs/src/installation.md", "ZedIndustries.Codoxa", "ZedIndustries.Zed"),
    (".github/workflows/after_release.yml", "ZedIndustries.Codoxa", "ZedIndustries.Zed"),
    ("tooling/xtask/src/tasks/workflows/after_release.rs", "ZedIndustries.Codoxa", "ZedIndustries.Zed"),
]

# Uses of those variants, in every Rust file.
VARIANT_USES = [("BaseKeymapContent::Zed", "BaseKeymapContent::Codoxa"), ("BaseKeymap::Zed", "BaseKeymap::Codoxa")]
# The scheme the CLI and the editor speak to each other, in every file.
SCHEME = ("zed-cli://", "codoxa-cli://")
SCHEMES = [SCHEME, ("zed-dock-action://", "codoxa-dock-action://")]


def apply_edits(dry_run):
    done = 0
    for path, old, new in EDITS:
        if not os.path.isfile(path):
            continue
        with open(path, encoding="utf-8") as file:
            text = file.read()
        if old not in text or (old in new and new in text):
            if old not in text and new not in text:
                print(f"drift: {path}: {old[:70]!r} matches nothing", file=sys.stderr)
        else:
            done += 1
            if not dry_run:
                with open(path, "w", encoding="utf-8") as file:
                    file.write(text.replace(old, new))
    for path in tracked_files():
        if path.endswith(".rs") and os.path.isfile(path):
            with open(path, encoding="utf-8", errors="ignore") as file:
                text = file.read()
            changed = text
            for old, new in [*SCHEMES, *VARIANT_USES]:
                changed = changed.replace(old, new)
            if changed != text:
                done += 1
                if not dry_run:
                    with open(path, "w", encoding="utf-8") as file:
                        file.write(changed)
    return done


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--sample", type=int, default=0)
    arguments = parser.parse_args()
    changed_files = changed_lines = 0
    per_rule = {pattern.pattern: 0 for pattern, _ in RULES}
    shown = 0
    for path in tracked_files():
        if not eligible(path):
            continue
        try:
            with open(path, encoding="utf-8", newline="") as file:
                original = file.read()
        except (UnicodeDecodeError, OSError):
            continue
        result = convert_text(original, path.endswith(".rs"))
        if result == original:
            continue
        lines = original.splitlines(keepends=True)
        converted = result.splitlines(keepends=True)
        changed_files += 1
        for before, after in zip(lines, converted):
            if before != after:
                changed_lines += 1
                for pattern, _ in RULES:
                    per_rule[pattern.pattern] += len(pattern.findall(before.replace("Zed Industries", "")))
                if arguments.dry_run and shown < arguments.sample:
                    shown += 1
                    print(f"{path}\n  - {before.rstrip()[:150]}\n  + {after.rstrip()[:150]}")
        if not arguments.dry_run:
            with open(path, "w", encoding="utf-8", newline="") as file:
                file.write(result)
    if not arguments.dry_run:
        folders = {m.group(1) for path in tracked_files() if (m := re.match(r"((?:.*/)?)\.zed/", path))}
        for parent in sorted(folders):
            if os.path.isdir(parent + ".zed") and not os.path.exists(parent + ".codoxa"):
                subprocess.check_call(["git", "mv", parent + ".zed", parent + ".codoxa"])
    edits = apply_edits(arguments.dry_run)
    print(f"{changed_files} files, {changed_lines} lines, {edits} exact edits" + (" (dry run)" if arguments.dry_run else ""))
    return 0


if __name__ == "__main__":
    sys.exit(main())
