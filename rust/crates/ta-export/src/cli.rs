//! Embeddable command entry points. The host supplies its adapter and output streams.
use crate::{
    ChatSource, Value,
    backup::{self, BackupFilters, BackupSource},
    export_filename, export_names,
    html::HtmlExport,
    media::MediaSource,
    parse_export_options, parse_export_window, write_chat_json,
};
pub use clap::Parser;
use clap::{CommandFactory, Subcommand};
use jiff::tz::TimeZone;
use std::{
    collections::BTreeSet,
    fs,
    io::{self, BufWriter, Seek, Write},
    path::{Path, PathBuf},
};

pub enum Lookup<'a> {
    Username(&'a str),
    Ref(&'a str),
    Id(i64),
}
/// Lookups must respect the account scope. A ref identifies at most one row.
pub trait ChatLookup: ChatSource {
    fn find(&mut self, by: Lookup<'_>, account: Option<i64>) -> io::Result<Vec<Value>>;
}

#[derive(Parser, Debug)]
#[command(
    name = "export-chat",
    about = "Export one chat as JSON or as HTML pages in a ZIP"
)]
pub struct ChatArgs {
    #[arg(long, allow_negative_numbers = true)]
    pub chat: String,
    #[arg(long)]
    pub account: Option<i64>,
    #[arg(long,default_value="json",value_parser=["json","html"])]
    pub format: String,
    #[arg(long)]
    pub media: Option<String>,
    #[arg(long)]
    pub max_file_mb: Option<String>,
    #[arg(long)]
    pub no_players: bool,
    #[arg(long)]
    pub from: Option<String>,
    #[arg(long)]
    pub to: Option<String>,
    #[arg(long)]
    pub changed_since: Option<String>,
    #[arg(short, long)]
    pub output: Option<PathBuf>,
    #[arg(long)]
    pub force: bool,
}

/// A publication found the destination taken. Writer errors never take this form.
struct Exists;

/// The mode for a file that replaces one with mode `mode`. When the
/// replacement could not take the replaced file's group, only the owner keeps
/// access: dropping just the group bits would move the old group's members to
/// the "other" bits, which can grant more (0o604).
#[cfg(unix)]
fn replaced_mode(mode: u32, group_kept: bool) -> u32 {
    if group_kept {
        mode & 0o777
    } else {
        mode & 0o700
    }
}

/// A new file `.export-*` in `dir`. `tempfile_in` would put its name into the
/// text of an error and take the system's error code away.
fn staged(
    dir: &Path,
    suffix: &str,
    #[cfg_attr(not(unix), expect(unused_variables))] mode: u32,
) -> io::Result<tempfile::NamedTempFile> {
    let mut options = fs::File::options();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
    tempfile::Builder::new()
        .prefix(".export-")
        .suffix(suffix)
        .make_in(dir, |path| options.open(path))
}

/// Name the output as the user gave it.
fn at_output(e: io::Error, output: &Path) -> io::Error {
    io::Error::new(e.kind(), format!("{e}: '{}'", output.display()))
}

/// The name 9.x prints for an error of the system.
fn os_error_type(e: &io::Error) -> &'static str {
    use io::ErrorKind as K;
    if e.raw_os_error().is_none() {
        return "OSError";
    }
    match e.kind() {
        K::PermissionDenied => "PermissionError",
        K::NotFound => "FileNotFoundError",
        K::AlreadyExists => "FileExistsError",
        K::IsADirectory => "IsADirectoryError",
        K::NotADirectory => "NotADirectoryError",
        _ => "OSError",
    }
}

/// Open and empty a file that exists. Linux can refuse `File::create` for
/// another user's file in a sticky folder.
fn existing(path: &Path) -> io::Result<fs::File> {
    fs::File::options().write(true).truncate(true).open(path)
}

/// An open file, or a path that the first bytes open and empty, as in 9.x: an
/// export that fails before them leaves the old content.
struct Output<'a>(Option<fs::File>, &'a Path);

impl Write for Output<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match &mut self.0 {
            Some(file) => file,
            none => none.insert(existing(self.1).or_else(|_| fs::File::create(self.1))?),
        }
        .write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn written<T>(
    output: Output<'_>,
    write: impl FnOnce(&mut BufWriter<Output<'_>>) -> io::Result<T>,
) -> io::Result<T> {
    let mut out = BufWriter::new(output);
    let result = write(&mut out)?;
    out.flush()?;
    Ok(result)
}

/// Write through a staging file, then publish it at `path`. The staging file is
/// owner-only while it is written. A replaced file keeps its own mode, group
/// and owner; a new file gets 0o666 less the umask. With `in_place`, an
/// existing file takes the bytes itself where its folder takes no staging file,
/// or where the file cannot be replaced (it is mounted) or would change hands.
fn atomic<T>(
    path: &Path,
    force: bool,
    in_place: bool,
    write: impl FnOnce(&mut BufWriter<Output<'_>>) -> io::Result<T>,
) -> io::Result<Result<T, Exists>> {
    use io::ErrorKind as K;
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown};
    let dir = path.parent().unwrap_or(Path::new("."));
    let in_place = in_place && path.is_file();
    // A file on another device than its folder is mounted there: no rename can
    // replace it, and the folder may have no room.
    #[cfg(unix)]
    if in_place && path.metadata()?.dev() != dir.join(".").metadata()?.dev() {
        return written(Output(None, path), write).map(Ok);
    }
    let temp = match staged(dir, ".part", 0o600) {
        Err(e) if in_place && matches!(e.kind(), K::PermissionDenied | K::ReadOnlyFilesystem) => {
            return written(Output(None, path), write).map(Ok);
        }
        temp => temp?,
    };
    let result = written(Output(Some(temp.as_file().try_clone()?), path), write)?;
    #[cfg(unix)]
    match fs::symlink_metadata(path) {
        Ok(m) if force && m.is_file() => {
            // The group bits belong to the replaced file's group.
            let mut file = temp.as_file();
            let kept =
                fchown(file, None, Some(m.gid())).is_ok() && file.metadata()?.gid() == m.gid();
            let mode = replaced_mode(m.permissions().mode(), kept);
            file.set_permissions(fs::Permissions::from_mode(mode))?;
            // The owner comes last: nobody gains access before the mode is
            // right, and a process may not set the mode of another's file.
            let _ = fchown(file, Some(m.uid()), None);
            // Should the copy fail, as on a full disk, the new file takes the
            // place of the old one all the same.
            if in_place
                && !(kept && file.metadata()?.uid() == m.uid())
                && let Ok(mut old) = fs::File::options().write(true).open(path)
                && let Ok(opened) = old.metadata()
                && (opened.dev(), opened.ino()) == (m.dev(), m.ino())
                && old.set_len(0).is_ok()
                && file.rewind().is_ok()
                && io::copy(&mut file, &mut old).is_ok()
            {
                return Ok(Ok(result));
            }
        }
        // An empty probe created 0o666 shows the umask without ever
        // widening the staging file or touching the process umask.
        _ => {
            let probe = staged(dir, ".mode", 0o666)?;
            let mode = probe.as_file().metadata()?.permissions();
            temp.as_file().set_permissions(mode)?;
        }
    }
    if force {
        if let Err(mut e) = temp.persist(path) {
            // A sticky folder refuses the rename and still takes a new file.
            let kinds = [K::ResourceBusy, K::CrossesDevices, K::PermissionDenied];
            if !in_place || !kinds.contains(&e.error.kind()) {
                return Err(e.error);
            }
            let mut file = existing(path)?;
            e.file.rewind()?;
            io::copy(e.file.as_file_mut(), &mut file)?;
        }
    } else if let Err(e) = temp.persist_noclobber(path) {
        if e.error.kind() == io::ErrorKind::AlreadyExists {
            return Ok(Err(Exists));
        }
        // A filesystem without hard links. Claim a vacant name first.
        if let Err(err) = fs::File::create_new(path) {
            if err.kind() == io::ErrorKind::AlreadyExists {
                return Ok(Err(Exists));
            }
            return Err(err);
        }
        if let Err(err) = e.file.persist(path) {
            let _ = fs::remove_file(path);
            return Err(err.error);
        }
    }
    Ok(Ok(result))
}

/// A device, a pipe or a link is opened and written, as in 9.x: a rename would
/// put a file in its place. Opening a link follows it, creates a missing target
/// and refuses a folder. A name in `/dev` can lead to a regular file and still
/// is no name to replace.
fn takes_bytes(path: &Path) -> bool {
    path.is_symlink()
        || fs::metadata(path)
            .is_ok_and(|m| !m.is_dir() && (!m.is_file() || path.starts_with("/dev")))
}

/// Writes to the first and fails once the second does: nobody waits for the
/// export then, and its unfinished file must go.
struct Watched<'a, F, W>(&'a mut F, &'a mut W);

impl<F: Write, W: Write> Write for Watched<'_, F, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.1.flush()?;
        self.0.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Notes whether the last write to the output failed, to tell that error from
/// one of the archive.
struct Noted<'a, W>(&'a mut W, &'a mut bool);

impl<W: Write> Write for Noted<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let result = self.0.write(bytes);
        *self.1 = result.is_err();
        result
    }
    fn flush(&mut self) -> io::Result<()> {
        let result = self.0.flush();
        *self.1 = result.is_err();
        result
    }
}

impl ChatArgs {
    fn lookup(&self, db: &mut dyn ChatLookup) -> io::Result<Vec<Value>> {
        if let Some(name) = self.chat.strip_prefix('@') {
            return db.find(Lookup::Username(name), self.account);
        }
        let matches = db.find(Lookup::Ref(&self.chat), self.account)?;
        let digits = self.chat.strip_prefix('-').unwrap_or(&self.chat);
        if matches.is_empty()
            && digits.len() <= 20
            && digits.bytes().all(|b| b.is_ascii_digit())
            && let Ok(id) = self.chat.parse()
        {
            return db.find(Lookup::Id(id), self.account);
        }
        Ok(matches)
    }
    pub fn run(
        &self,
        db: &mut dyn ChatLookup,
        media: &mut dyn MediaSource,
        tz: TimeZone,
        version: &str,
        stdout: &mut impl Write,
        stderr: &mut impl Write,
    ) -> i32 {
        self.execute(db, media, tz, version, stdout, stderr)
            .unwrap_or_else(|e| {
                // A driver or filesystem error can contain a row or local path.
                let _ = writeln!(stderr, "Export failed: {}", os_error_type(&e));
                1
            })
    }
    fn execute(
        &self,
        db: &mut dyn ChatLookup,
        media: &mut dyn MediaSource,
        tz: TimeZone,
        version: &str,
        stdout: &mut impl Write,
        stderr: &mut impl Write,
    ) -> io::Result<i32> {
        let parsed = parse_export_options(
            &self.format,
            self.media.as_deref(),
            self.max_file_mb.as_deref(),
            self.no_players.then_some("false"),
        )
        .and_then(|opts| {
            Ok((
                opts,
                parse_export_window(
                    self.from.as_deref(),
                    self.to.as_deref(),
                    self.changed_since.as_deref(),
                )?,
            ))
        });
        let (options, window) = match parsed {
            Ok(v) => v,
            Err(e) => {
                writeln!(stderr, "Export refused: {e}")?;
                return Ok(2);
            }
        };
        let to_stdout = self.output.as_deref() == Some(Path::new("-"));
        if to_stdout && options.is_some() {
            writeln!(
                stderr,
                "Export refused: --output - writes JSON only; give a file name for --format html"
            )?;
            return Ok(2);
        }
        let matches = self.lookup(db)?;
        let Some(row) = matches.first() else {
            writeln!(stderr, "Chat not found.")?;
            return Ok(1);
        };
        if matches.len() > 1 {
            let accounts: BTreeSet<_> = matches
                .iter()
                .filter_map(|r| r["account_id"].as_i64())
                .collect();
            if accounts.len() == 1 {
                writeln!(
                    stderr,
                    "Export refused: more than one chat holds that username; pass the chat id or ref."
                )?;
            } else {
                let ids = accounts
                    .into_iter()
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                writeln!(
                    stderr,
                    "Export refused: accounts {ids} all hold that chat; pass --account."
                )?;
            }
            return Ok(2);
        }
        if to_stdout {
            write_chat_json(db, row, &window, stdout)?;
            stdout.flush()?;
            return Ok(0);
        }
        let path = match &self.output {
            Some(p) => p.clone(),
            None => {
                std::env::current_dir()?.join(export_filename(&export_names(row).1, &self.format))
            }
        };
        let exists = format!(
            "Export refused: {} exists; pass --force to replace it.",
            path.display()
        );
        if !self.force && path.symlink_metadata().is_ok() {
            writeln!(stderr, "{exists}")?;
            return Ok(2);
        }
        let result = atomic(&path, self.force, false, |out| {
            let out = &mut Watched(out, stdout);
            if let Some(options) = &options {
                HtmlExport {
                    options,
                    timezone: tz,
                    version,
                    media,
                }
                .write(db, row, &window, out)?;
            } else {
                write_chat_json(db, row, &window, out)?;
            }
            Ok(())
        });
        if result?.is_err() {
            writeln!(stderr, "{exists}")?;
            return Ok(2);
        }
        writeln!(stderr, "Exported to {}", path.display())?;
        Ok(0)
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "export-backup",
    about = "Export Telegram backup data for recovery"
)]
pub struct BackupArgs {
    #[command(subcommand)]
    pub command: Option<BackupCommand>,
}
#[derive(Subcommand, Debug)]
pub enum BackupCommand {
    /// Export messages to JSON
    Export {
        #[arg(short, long)]
        output: PathBuf,
        #[arg(short = 'c', long, allow_negative_numbers = true)]
        chat_id: Option<i64>,
        #[arg(short, long)]
        start_date: Option<String>,
        #[arg(short, long)]
        end_date: Option<String>,
        #[arg(long)]
        changed_since: Option<String>,
    },
    /// List all backed up chats
    ListChats,
    /// Show backup statistics
    Stats,
}
impl BackupArgs {
    pub fn run(
        &self,
        source: &mut dyn BackupSource,
        stdout: &mut impl Write,
        stderr: &mut impl Write,
    ) -> i32 {
        // Use the writer's own snapshot and check before creating any output.
        if let Some(BackupCommand::Export {
            chat_id: Some(id), ..
        }) = self.command
        {
            match source.has_chat(id) {
                Ok(found) if !found || id == 0 => {
                    let _ = writeln!(stderr, "Chat not found.");
                    return 1;
                }
                Err(error) => {
                    let _ = writeln!(stderr, "Export failed: {error}");
                    return 1;
                }
                Ok(_) => {}
            }
        }
        match self.execute(source, stdout, stderr) {
            Ok(()) => 0,
            Err(e) => {
                let _ = writeln!(stderr, "Export failed: {e}");
                1
            }
        }
    }
    fn execute(
        &self,
        source: &mut dyn BackupSource,
        stdout: &mut impl Write,
        stderr: &mut impl Write,
    ) -> io::Result<()> {
        match &self.command {
            None => writeln!(stdout, "{}", Self::command().render_help()),
            Some(BackupCommand::ListChats) => backup::list_chats(&source.chats()?, stdout),
            Some(BackupCommand::Stats) => backup::show_statistics(source.statistics()?, stdout),
            Some(BackupCommand::Export {
                output,
                chat_id,
                start_date,
                end_date,
                changed_since,
            }) => {
                let filters = BackupFilters {
                    chat_id: *chat_id,
                    start_date: start_date.clone(),
                    end_date: end_date.clone(),
                    changed_since: changed_since.clone(),
                };
                filters.query()?;
                writeln!(stderr, "Starting export...")?;
                if let Some(parent) = output.parent() {
                    fs::create_dir_all(parent).map_err(|e| at_output(e, output))?;
                }
                // An error of the archive is not about the output.
                let mut unread = false;
                let write = |out: &mut BufWriter<Output<'_>>| {
                    let mut refused = false;
                    let out = &mut Noted(out, &mut refused);
                    let count = backup::write_backup(source, &filters, out);
                    unread = count.is_err() && !refused;
                    count
                };
                let count = if takes_bytes(output) {
                    written(Output(None, output), write).map(Ok)
                } else {
                    atomic(output, true, true, write)
                }
                .map_err(|e| if unread { e } else { at_output(e, output) })?
                .map_err(|Exists| io::Error::from(io::ErrorKind::AlreadyExists))?;
                writeln!(stderr, "Exported {count} messages to {}", output.display())?;
                writeln!(
                    stderr,
                    "File size: {:.2} KB",
                    output.metadata()?.len() as f64 / 1024.
                )
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::replaced_mode;

    #[test]
    fn replaced_mode_without_the_group_is_owner_only() {
        assert_eq!(replaced_mode(0o100640, true), 0o640);
        assert_eq!(replaced_mode(0o640, false), 0o600);
        assert_eq!(replaced_mode(0o604, false), 0o600);
        assert_eq!(replaced_mode(0o646, false), 0o600);
    }
}
