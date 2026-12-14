// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
#![recursion_limit = "256"]

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    ta_cli::run().await
}
