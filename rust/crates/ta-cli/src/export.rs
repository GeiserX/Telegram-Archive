// SPDX-License-Identifier: GPL-3.0-or-later
//! Bridge ta-command's borrowed streams to the synchronous ta-export writers.
//! The writers own validation of the original filter strings, atomic file
//! installation, naming, and diagnostics for refusals.
mod media;
mod message;
mod source;
#[cfg(test)]
mod tests;

use crate::storage::with_db;
use source::Source;
use std::io::{self, BufWriter, Write};
use ta_command::{Context, Export, ExportChat, Failure, Format, HandlerResult, optional_id};
use ta_db::Database;
use ta_export::cli::{BackupArgs, BackupCommand, ChatArgs};
use tokio::sync::mpsc;

pub async fn backup(ctx: Context<'_>, args: Export) -> HandlerResult {
    let command = BackupCommand::Export {
        output: args.output.into(),
        chat_id: optional_id(args.chat_id.as_ref())?,
        start_date: args.start_date,
        end_date: args.end_date,
        changed_since: args.changed_since,
    };
    let args = BackupArgs {
        command: Some(command),
    };
    run(ctx, move |source, _, out, err| args.run(source, out, err)).await
}

pub async fn chat(ctx: Context<'_>, args: ExportChat) -> HandlerResult {
    let args = ChatArgs {
        chat: args.chat,
        account: optional_id(args.account.as_ref())?,
        format: match args.format {
            Format::Html => "html",
            Format::Json => "json",
        }
        .into(),
        media: args.media,
        max_file_mb: args.max_file_mb,
        no_players: args.no_players,
        from: args.from_date,
        to: args.to_date,
        changed_since: args.changed_since,
        output: args.output.map(Into::into),
        force: args.force,
    };
    let mut files = media::Files::new(&ctx);
    let zone = ta_export::export_timezone(Some(ctx.config.viewer.viewer_timezone.name()));
    run(ctx, move |source, db, out, err| {
        files.attach(db);
        args.run(source, &mut files, zone, ta_export::APP_VERSION, out, err)
    })
    .await
}

// A slow stdout must not buffer the entire chat. Dropping the receiver on
// failure also releases a worker blocked on sending the next chunk.
struct Output(mpsc::Sender<Vec<u8>>);

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = bytes.len().min(ta_export::CHUNK);
        self.0
            .blocking_send(bytes[..n].to_vec())
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.0.is_closed() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }
}

async fn run(
    ctx: Context<'_>,
    write: impl FnOnce(&mut Source, Database, &mut BufWriter<Output>, &mut Vec<u8>) -> i32
    + Send
    + 'static,
) -> HandlerResult {
    with_db(ctx.env, async |db| {
        let mut source = Source::begin(db)
            .await
            .map_err(|_| Failure::failed("Export failed: DatabaseError"))?;
        let (tx, mut rx) = mpsc::channel(2);
        let db = db.clone();
        let worker = tokio::task::spawn_blocking(move || {
            let mut err = Vec::new();
            let code = write(&mut source, db, &mut BufWriter::new(Output(tx)), &mut err);
            (code, err)
        });
        while let Some(chunk) = rx.recv().await {
            ctx.out.write_all(&chunk)?;
        }
        let (code, err) = worker
            .await
            .map_err(|_| Failure::failed("Cannot finish the export."))?;
        if code == 2 {
            return Err(Failure::Refused(
                String::from_utf8_lossy(&err).trim_end().into(),
            ));
        }
        ctx.err.write_all(&err)?;
        if code == 0 {
            ctx.out.flush()?;
            Ok(())
        } else {
            Err(Failure::Reported)
        }
    })
    .await
}
