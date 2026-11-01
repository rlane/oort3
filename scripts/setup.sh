#!/bin/bash -eu
cargo install cargo-workspaces

eval "$(fnm env)"

cd ../firebase
fnm use
npm install
