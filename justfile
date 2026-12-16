# Development tasks.
default:
    @just --list

#[ Documentation ]

# Generate and update all derived documentation across the workspace.
docs:
    tomet export .
    tomet format -i .

# Check that all documents parse, format cleanly, and match export targets.
docs-check:
    tomet check .
    tomet format --check .
    tomet export --check .
    @if [ -f .writ.tmt ] && command -v twrit >/dev/null 2>&1; then \
        twrit check .; \
    fi

#[ Build & Distribution ]

# Build release binaries for Linux and Windows into `dist/`.
dist: dist-linux dist-windows

# Build Linux release binaries into `dist/linux/`.
dist-linux:
    cargo build --release --workspace
    mkdir -p dist/linux
    cp -f \
        target/release/omniput \
        target/release/omniput-daemon \
        target/release/omniput-gui \
        target/release/omniput-clipboard \
        target/release/omniput-overlay \
        target/release/omniput-ref \
        target/release/omniput-drop \
        target/release/omniput-audio \
        target/release/omniput-inputd \
        dist/linux/

# Build Windows release binaries into `dist/windows/`.
dist-windows:
    cargo build --release --target x86_64-pc-windows-gnu
    mkdir -p dist/windows
    cp -f \
        target/x86_64-pc-windows-gnu/release/omniput.exe \
        target/x86_64-pc-windows-gnu/release/omniput-daemon.exe \
        target/x86_64-pc-windows-gnu/release/omniput-gui.exe \
        target/x86_64-pc-windows-gnu/release/omniput-clipboard.exe \
        target/x86_64-pc-windows-gnu/release/omniput-overlay.exe \
        target/x86_64-pc-windows-gnu/release/omniput-ref.exe \
        target/x86_64-pc-windows-gnu/release/omniput-drop.exe \
        target/x86_64-pc-windows-gnu/release/omniput-audio.exe \
        dist/windows/
