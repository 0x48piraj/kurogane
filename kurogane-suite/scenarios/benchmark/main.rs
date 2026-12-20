//! Measures command latency and throughput between a page and Rust.
//!
//! The page echoes JSON calls and binary payloads of several sizes. Each test
//! runs warm-up rounds before the rounds it reports. A button copies the
//! results as JSON.

use kurogane::App;
use serde_json::Value;

fn main() {
    kurogane_suite::logging();
    App::new("scenarios/benchmark/frontend")
        .command("echo", |payload: Value, _: &kurogane::AppHandle| {
            Ok(payload)
        })
        .binary_command("echo_binary", |data: &[u8], _: &kurogane::AppHandle| {
            Ok(data.to_vec())
        })
        .run_or_exit();
}
