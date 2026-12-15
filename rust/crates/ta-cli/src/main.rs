// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
#![recursion_limit = "256"]
#![deny(clippy::print_stdout, clippy::print_stderr)]
#![cfg_attr(test, allow(clippy::print_stdout, clippy::print_stderr))]

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    ta_cli::run().await
}
