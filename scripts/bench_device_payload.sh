#!/usr/bin/env bash
# Compare device payload preparation only. Includes the same fresh input
# allocation in both timings. No RPC, encoding, transport framing or Raft.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
version=$(awk '$0 == "name = \"bytes\"" {getline; gsub(/"/, "", $3); print $3; exit}' "$root/Cargo.lock")
test -n "$version"
work=$(mktemp -d "${TMPDIR:-/tmp}/privchat-payload.XXXXXXXX")
export CARGO_TARGET_DIR="$work/target"
cd "$work"
cleanup() {
    cargo clean --offline --target-dir "$work/target" || true
    rm -rf "$work"
}
trap cleanup EXIT
mkdir src
cat >Cargo.toml <<EOF
[package]
name = "device-payload"
version = "0.1.0"
edition = "2021"
[dependencies]
bytes = "=$version"
[workspace]
EOF
cat >src/main.rs <<'RS'
use bytes::Bytes;
use std::{hint::black_box, time::Instant};

fn run<const SHARED: bool>(source: &[u8], devices: usize, rounds: usize) -> f64 {
    let start = Instant::now();
    for _ in 0..rounds {
        let encoded = black_box(source.to_vec());
        if SHARED {
            let shared = Bytes::from(encoded);
            if devices == 1 {
                black_box(shared);
            } else {
                for _ in 0..devices {
                    black_box(shared.clone());
                }
            }
        } else {
            for _ in 0..devices {
                // Cloning the move closure copied its captured Vec. The
                // per-session async task then cloned the Vec a second time.
                let captured = black_box(encoded.clone());
                black_box(Bytes::from(captured.clone()));
            }
        }
    }
    start.elapsed().as_nanos() as f64 / rounds as f64
}

fn main() {
    println!("bytes devices prior_ns shared_ns (median per fanout including common input copy)");
    for len in [256, 4096, 65536] {
        let source = vec![7; len];
        for devices in [1, 3, 8] {
            let rounds = (16_777_216 / len).max(512);
            let mut prior = [0.0; 9];
            let mut shared = prior;
            for i in 0..9 {
                if i % 2 == 0 {
                    prior[i] = run::<false>(&source, devices, rounds);
                    shared[i] = run::<true>(&source, devices, rounds);
                } else {
                    shared[i] = run::<true>(&source, devices, rounds);
                    prior[i] = run::<false>(&source, devices, rounds);
                }
            }
            prior.sort_by(f64::total_cmp);
            shared.sort_by(f64::total_cmp);
            println!("{len} {devices} {:.1} {:.1}", prior[4], shared[4]);
        }
    }
}
RS
CARGO_PROFILE_RELEASE_STRIP=none cargo run --offline --release --quiet
