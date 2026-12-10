FROM rust:1.98.0-bookworm

RUN apt-get update && apt-get install -y --no-install-recommends \
    libglib2.0-bin openbox openssh-server python3 xauth xfonts-base xterm xvfb \
    && rm -rf /var/lib/apt/lists/*

ARG BRIDGE_REV=4bc0f360a11a11f435c3f281403140e6b94c3d2f
RUN cargo install --locked --git https://github.com/omarchy-launchpad/x11-bridge.git \
    --rev "$BRIDGE_REV" --root /opt/bridge --bin x11-bridge-agent x11-bridge-agent

WORKDIR /work
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY src ./src
RUN cargo clippy --locked --all-targets -- -D warnings && cargo test --locked --all-targets \
    && cargo build --locked
COPY tests/guest-ssh.sh tests/guest_ssh.py tests/bridge-gate.py ./tests/
CMD ["bash","tests/guest-ssh.sh"]
