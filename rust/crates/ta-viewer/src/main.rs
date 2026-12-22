// SPDX-License-Identifier: GPL-3.0-or-later
use std::process::ExitCode;

fn main() -> ExitCode {
    if std::env::args_os().nth(1).is_some() {
        ta_say::err!(
            "telegram-archive-viewer accepts no arguments. Remove the command override and set VIEWER_HOST and VIEWER_PORT."
        );
        return ExitCode::from(2);
    }
    ta_viewer::serve()
}
