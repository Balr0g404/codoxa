#!/usr/bin/env sh
set -eu

# Installs the Codoxa beta (Linux x86_64) into ~/.local, the way Zed's
# install.sh does: the app in ~/.local/codoxa.app, `codoxa` linked in
# ~/.local/bin, a launcher entry in ~/.local/share/applications.
#
#   ./install-beta.sh                       # from the unpacked tarball (next to bin/)
#   ./install-beta.sh codoxa-*.tar.gz       # from a tarball
#   CODOXA_BUNDLE_URL=https://... ./install-beta.sh   # downloads the tarball
#   ./install-beta.sh --uninstall           # removes it (data in ~/.local/share/codoxa is kept)

APP_DIR="$HOME/.local/codoxa.app"
BIN_LINK="$HOME/.local/bin/codoxa"
DESKTOP_FILE="$HOME/.local/share/applications/codoxa.desktop"

uninstall() {
    rm -rf "$APP_DIR" "$BIN_LINK" "$DESKTOP_FILE"
    echo "Codoxa has been removed. Its data is still in ~/.local/share/codoxa."
}

main() {
    if [ "${1:-}" = "--uninstall" ]; then
        uninstall
        exit 0
    fi

    if [ "$(uname -s)" != "Linux" ]; then
        echo "The Codoxa beta is only built for Linux"
        exit 1
    fi
    case "$(uname -m)" in
        x86_64 | amd64) ;;
        *)
            echo "The Codoxa beta is only built for x86_64"
            exit 1
            ;;
    esac

    temp="$(mktemp -d "${TMPDIR:-/tmp}/codoxa-XXXXXX")"
    trap 'rm -rf "$temp"' EXIT

    here="$(cd "$(dirname "$0")" && pwd)"
    bundle="${1:-${CODOXA_BUNDLE_PATH:-}}"
    stage=""

    if [ -n "$bundle" ]; then
        [ -f "$bundle" ] || { echo "No such file: $bundle"; exit 1; }
        verify "$bundle"
        mkdir -p "$temp/unpacked"
        tar -xzf "$bundle" -C "$temp/unpacked" --strip-components=1
        stage="$temp/unpacked"
    elif [ -n "${CODOXA_BUNDLE_URL:-}" ]; then
        fetch_tool
        echo "Downloading $CODOXA_BUNDLE_URL"
        fetch "$CODOXA_BUNDLE_URL" > "$temp/codoxa.tar.gz"
        mkdir -p "$temp/unpacked"
        tar -xzf "$temp/codoxa.tar.gz" -C "$temp/unpacked" --strip-components=1
        stage="$temp/unpacked"
    elif [ -x "$here/bin/codoxa" ]; then
        stage="$here"
    else
        echo "Nothing to install: run this from the unpacked tarball, or pass the tarball"
        echo "(./install-beta.sh codoxa-*.tar.gz), or set CODOXA_BUNDLE_URL."
        exit 1
    fi

    [ -x "$stage/bin/codoxa" ] || { echo "$stage/bin/codoxa is missing: this is not a Codoxa beta package"; exit 1; }

    # Install
    rm -rf "$APP_DIR"
    mkdir -p "$APP_DIR"
    cp -r "$stage/bin" "$stage/runtimes" "$APP_DIR/"
    for extra in README-BETA.md LICENSE-GPL; do
        [ -f "$stage/$extra" ] && cp "$stage/$extra" "$APP_DIR/"
    done
    icon=""
    if [ -f "$stage/share/codoxa.png" ]; then
        mkdir -p "$APP_DIR/share"
        cp "$stage/share/codoxa.png" "$APP_DIR/share/codoxa.png"
        icon="$APP_DIR/share/codoxa.png"
    fi

    check_libraries
    check_node

    # Link the binary
    mkdir -p "$HOME/.local/bin" "$HOME/.local/share/applications"
    ln -sf "$APP_DIR/bin/codoxa" "$BIN_LINK"

    # Launcher entry
    cat > "$DESKTOP_FILE" <<EOF
[Desktop Entry]
Version=1.0
Type=Application
Name=Codoxa
GenericName=Text Editor
Comment=A code editor that runs VS Code extensions.
TryExec=$APP_DIR/bin/codoxa
StartupNotify=true
StartupWMClass=dev.zed.Zed
Exec=$APP_DIR/bin/codoxa %U
${icon:+Icon=$icon}
Categories=Utility;TextEditor;Development;IDE;
MimeType=text/plain;application/x-zerosize;x-scheme-handler/codoxa;
Actions=NewWorkspace;

[Desktop Action NewWorkspace]
Exec=$APP_DIR/bin/codoxa --new %U
Name=Open a new workspace
EOF

    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database "$HOME/.local/share/applications" >/dev/null 2>&1 || true
    fi

    if [ "$(command -v codoxa 2>/dev/null || true)" = "$BIN_LINK" ]; then
        echo "Codoxa has been installed. Run with 'codoxa'"
    else
        echo "Codoxa has been installed. To run it from your terminal, add ~/.local/bin to your PATH"
        echo "Run:"
        case "${SHELL:-}" in
            *zsh)
                echo "   echo 'export PATH=\$HOME/.local/bin:\$PATH' >> ~/.zshrc"
                echo "   source ~/.zshrc"
                ;;
            *fish)
                echo "   fish_add_path -U $HOME/.local/bin"
                ;;
            *)
                echo "   echo 'export PATH=\$HOME/.local/bin:\$PATH' >> ~/.bashrc"
                echo "   source ~/.bashrc"
                ;;
        esac
        echo "To run Codoxa now: ~/.local/bin/codoxa"
    fi
    echo "Read $APP_DIR/README-BETA.md before the first start."
}

# The .sha256 file next to a tarball, when there is one.
verify() {
    if [ -f "$1.sha256" ] && command -v sha256sum >/dev/null 2>&1; then
        expected="$(cut -d' ' -f1 "$1.sha256")"
        actual="$(sha256sum "$1" | cut -d' ' -f1)"
        if [ "$expected" != "$actual" ]; then
            echo "The checksum of $1 does not match $1.sha256: download it again."
            exit 1
        fi
    fi
}

fetch_tool() {
    if command -v curl >/dev/null 2>&1; then
        fetch() { curl -fL "$@"; }
    elif command -v wget >/dev/null 2>&1; then
        fetch() { wget -O- "$@"; }
    else
        echo "Could not find 'curl' or 'wget' in your path"
        exit 1
    fi
}

check_libraries() {
    command -v ldd >/dev/null 2>&1 || return 0
    missing="$(ldd "$APP_DIR/bin/codoxa" 2>/dev/null | sed -n 's/^[[:space:]]*\(.*\) => not found$/\1/p')"
    if [ -n "$missing" ]; then
        echo "Warning: your system is missing libraries that Codoxa needs:"
        echo "$missing" | sed 's/^/    /'
        if command -v dnf >/dev/null 2>&1; then
            echo "On Fedora: sudo dnf install vulkan-loader mesa-vulkan-drivers libxkbcommon-x11 alsa-lib"
        elif command -v apt-get >/dev/null 2>&1; then
            echo "On Debian or Ubuntu: sudo apt install libvulkan1 mesa-vulkan-drivers libxkbcommon-x11-0 libasound2"
        else
            echo "Install them with your package manager, or Codoxa will fail to start."
        fi
    fi
}

check_node() {
    if ! command -v node >/dev/null 2>&1; then
        echo "Warning: Node.js is not installed. VS Code extensions run in it (Node 20 or newer)."
        if command -v dnf >/dev/null 2>&1; then
            echo "On Fedora: sudo dnf install nodejs"
        elif command -v apt-get >/dev/null 2>&1; then
            echo "On Debian or Ubuntu: sudo apt install nodejs (20 or newer)"
        fi
        return 0
    fi
    major="$(node --version | sed 's/^v\([0-9]*\).*/\1/')"
    if [ "${major:-0}" -lt 20 ]; then
        echo "Warning: Node.js $(node --version) is too old for VS Code extensions (20 or newer)."
    fi
}

main "$@"
