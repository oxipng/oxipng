#!/bin/sh -eu

cargo run --quiet --locked -- -V >MANUAL.txt
# Redirect all streams to prevent detection of the terminal width and force
# an internal default of 100 characters
cargo run --quiet --locked -- --help >>MANUAL.txt 2>/dev/null </dev/null
