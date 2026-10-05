# The image Codoxa's beta package is built in: an older glibc than the
# developer machine's, so that the binary starts on the distributions testers
# use. Ubuntu 22.04 (glibc 2.35) by default, the oldest system still supported
# among Debian, Ubuntu and Fedora: the package then runs on Ubuntu 22.04 and
# later, Debian 12 and later, Fedora 36 and later, and any system with glibc
# 2.35 or newer. (BASE=fedora:42 builds for glibc 2.41 and newer only.)
#
#   docker build -t codoxa-beta-builder -f script/beta/Dockerfile script
ARG BASE=ubuntu:22.04
FROM ${BASE}
ENV DEBIAN_FRONTEND=noninteractive

# The dependencies the repository itself lists for each distribution; the
# last step (rustup) is replaced below, with a fixed toolchain.
COPY linux /tmp/script-linux
RUN sed -i 's|^  which rustup.*$|  true|' /tmp/script-linux && bash /tmp/script-linux && rm /tmp/script-linux

# WebRTC (livekit) is C++20 and needs GCC 12 or newer: Ubuntu 22.04's default
# GCC 11 rejects it. On Debian-based images, GCC 12 becomes `gcc`, `g++`, `cc`
# and `c++` (still the system's glibc and libstdc++ 12).
RUN if command -v apt-get >/dev/null; then \
      apt-get update && apt-get install -y gcc-12 g++-12 \
      && for tool in gcc g++ cc c++; do \
           update-alternatives --install /usr/bin/$tool $tool /usr/bin/$( [ $tool = gcc -o $tool = cc ] && echo gcc-12 || echo g++-12 ) 200; \
         done \
      && rm -rf /var/lib/apt/lists/*; \
    fi

# The Rust toolchain of rust-toolchain.toml, installed for everyone (the build
# runs as the developer's own user, with a cache folder of its own).
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.98.1 \
    && chmod -R a+rX /opt/rustup /opt/cargo
# Fixed here, so that rust-toolchain.toml's extra targets (WebAssembly, musl)
# are not installed on the first build: the editor needs none of them.
ENV RUSTUP_TOOLCHAIN=1.98.1

WORKDIR /src/codoxa
