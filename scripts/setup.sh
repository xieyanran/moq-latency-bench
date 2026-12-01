#!/usr/bin/env bash
# Builds the probes, installs the pinned Cloudflare relay into .tools/, and
# creates a self-signed certificate for localhost.
set -eu
cd "$(dirname "$0")/.."

MOQ_RS_REV=f9d1880f62451b729d0594dfb98d417b3f3d81d8

cargo build --release
cargo install --locked --git https://github.com/cloudflare/moq-rs --rev "$MOQ_RS_REV" \
  moq-relay-ietf --root .tools

mkdir -p certs
if [ ! -f certs/localhost.crt ]; then
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -days 30 -nodes \
    -subj "/CN=localhost" -addext "subjectAltName=DNS:localhost,IP:127.0.0.1" \
    -keyout certs/localhost.key -out certs/localhost.crt
fi
echo "ready: scripts/run-matrix.sh"
