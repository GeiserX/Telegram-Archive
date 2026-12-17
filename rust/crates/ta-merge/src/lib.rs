//! Add accounts from a stopped archive to another at schema revision 044.
//! The source is read-only. New files can survive a failed transaction and
//! are recognized on retry. Reports never contain paths, labels or chat IDs.

mod db;
mod media;
mod parents;
mod rows;

use std::{collections::BTreeMap, fmt, path::PathBuf};

use db::{Db, Location, ids};
use indexmap::IndexMap;
pub use media::{MediaPlan, media_relative_path};
use parents::Missing;
pub use rows::remap_metadata_key;

pub const HEAD_REVISION: &str = "044";
pub type AccountMap = BTreeMap<i64, i64>;
pub type Counts = IndexMap<&'static str, u64>;
pub type Result<T> = std::result::Result<T, MergeError>;

/// No Debug implementation: URLs may include credentials.
#[derive(Default)]
pub struct MergeOptions {
    pub source: String,
    pub target_url: String,
    pub target_media: PathBuf,
    pub source_media: Option<PathBuf>,
    pub dry_run: bool,
    pub account: Option<String>,
    pub add_missing_parents: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct MergeReport {
    pub dry_run: bool,
    pub account_ids: AccountMap,
    pub rows: Counts,
    pub media: Option<MediaPlan>,
    pub transcript_links_dropped: u64,
    pub placeholders: Counts,
    /// Media rows imported without a file: the target holds another file at their path.
    pub media_pending: u64,
}

#[derive(Debug)]
pub enum MergeError {
    Refused(String),
    Database,
    CommitUnconfirmed,
    File,
    Random,
}

fn refused(reason: impl Into<String>) -> MergeError {
    MergeError::Refused(reason.into())
}

impl From<sqlx::Error> for MergeError {
    fn from(_: sqlx::Error) -> Self {
        Self::Database
    }
}
impl From<std::io::Error> for MergeError {
    fn from(_: std::io::Error) -> Self {
        Self::File
    }
}
impl fmt::Display for MergeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(reason) => f.write_str(reason),
            Self::CommitUnconfirmed => f.write_str(
                "the database did not confirm the commit. Check the target archive before retrying",
            ),
            Self::Database => f.write_str("DatabaseError"),
            Self::File => f.write_str("IOError"),
            Self::Random => f.write_str("RandomError"),
        }
    }
}
impl std::error::Error for MergeError {}

pub async fn merge_archives(options: &MergeOptions) -> Result<MergeReport> {
    let source = Location::parse(&options.source)?;
    let target = Location::parse(&options.target_url)?;
    if source.same(&target) {
        return Err(refused("the source and the target are the same database"));
    }
    let root = match (&options.source_media, &source) {
        (Some(path), _) if !path.is_dir() => {
            return Err(refused("the --source-media folder does not exist"));
        }
        (Some(path), _) => Some(path.clone()),
        (None, Location::File(path)) => path
            .parent()
            .map(|dir| dir.join("media"))
            .filter(|p| p.is_dir()),
        _ => None,
    };
    let mut source = source.open(true).await?;
    let mut target = target.open(false).await?;
    let result = run(&mut source, &mut target, options, root.as_deref()).await;
    let _ = source.finish(false).await;
    if result.is_ok() && !options.dry_run {
        target
            .finish(true)
            .await
            .map_err(|_| MergeError::CommitUnconfirmed)?;
    } else {
        target.finish(false).await?;
    }
    result
}

async fn run(
    source: &mut Db,
    target: &mut Db,
    options: &MergeOptions,
    root: Option<&std::path::Path>,
) -> Result<MergeReport> {
    let src = source.revision().await?;
    let dst = target.revision().await?;
    if src != HEAD_REVISION || dst != HEAD_REVISION {
        return Err(refused(format!(
            "both archives must be at schema revision {HEAD_REVISION}: the source is at {src} and the target at {dst}. Upgrade both installs and run migrations first"
        )));
    }
    target.lock_accounts().await?;
    if target
        .number("SELECT count(*) FROM metadata WHERE key='backup_in_progress' AND value='1'")
        .await?
        != 0
    {
        return Err(refused(
            "the target's records say a backup is running. Stop the target install first",
        ));
    }

    let (accounts, map) = rows::accounts(source, target, options.account.as_deref()).await?;
    let selected = ids(map.keys().copied());
    let new_ids = ids(map.values().copied());
    let metadata = rows::preflight(source, target, &map, &selected).await?;
    let missing = Missing::find(source, target, &selected, options.add_missing_parents).await?;
    let filter = options.account.as_ref().map(|_| selected.as_str());
    let mut counts = Counts::from([("accounts", accounts.len() as u64)]);
    counts.extend(rows::shared(source, target, filter, root, false).await?);
    counts.extend(rows::scoped_counts(source, &selected).await?);
    counts.insert("metadata", metadata.len() as u64);
    let pending = media::pending(source, root, &options.target_media, &selected).await?;
    let mut report = MergeReport {
        dry_run: options.dry_run,
        account_ids: map,
        rows: counts,
        media: None,
        transcript_links_dropped: 0,
        placeholders: missing.counts(),
        media_pending: pending.len() as u64,
    };
    if let Some(root) = root {
        report.media = Some(
            media::pass(
                source,
                target,
                root,
                &options.target_media,
                &selected,
                &new_ids,
                false,
            )
            .await?,
        );
    }
    if options.dry_run {
        return Ok(report);
    }

    let before = rows::global_counts(target).await?;
    for batch in accounts.chunks(db::BATCH) {
        target.insert("accounts", batch).await?;
    }
    target.resync("accounts").await?;
    rows::shared(source, target, filter, root, true).await?;
    missing.insert(target, "users", &report.account_ids).await?;
    report.transcript_links_dropped = rows::copy_scoped(
        source,
        target,
        &selected,
        &report.account_ids,
        &missing,
        &pending,
    )
    .await?;
    for batch in metadata.chunks(db::BATCH) {
        target.insert("metadata", batch).await?;
    }
    // Recount scoped rows under their new IDs and global rows by delta.
    // This catches silent omissions from triggers even on shared tables.
    let mut copied = rows::global_counts(target).await?;
    copied.extend(rows::scoped_counts(target, &new_ids).await?);
    let wrong: Vec<_> = copied
        .iter()
        .filter_map(|(&table, &count)| {
            let expected = before.get(table).copied().unwrap_or_default()
                + report.rows[table]
                + report.placeholders.get(table).copied().unwrap_or_default();
            (count != expected).then_some(table)
        })
        .collect();
    if !wrong.is_empty() {
        return Err(refused(format!(
            "row counts in the target do not match the source for: {}",
            wrong.join(", ")
        )));
    }
    if let Some(root) = root {
        report.media = Some(
            media::pass(
                source,
                target,
                root,
                &options.target_media,
                &selected,
                &new_ids,
                true,
            )
            .await?,
        );
    }
    Ok(report)
}

pub fn format_report(report: &MergeReport) -> Vec<String> {
    let heading = if report.dry_run {
        "[DRY RUN] Merge plan, nothing written:"
    } else {
        "Merge complete:"
    };
    let mut lines = vec![heading.to_string()];
    for (old, new) in &report.account_ids {
        lines.push(format!("  Source account {old} -> target account {new}"));
    }
    lines.push("  Rows per table:".into());
    for (table, count) in &report.rows {
        lines.push(format!("    {table}: {count}"));
    }
    if !report.placeholders.is_empty() {
        lines.push("  Placeholder parent rows added:".into());
        for (table, count) in &report.placeholders {
            lines.push(format!("    {table}: {count}"));
        }
    }
    if report.transcript_links_dropped > 0 {
        lines.push(format!(
            "  Transcript copy links left empty (source row not merged): {}",
            report.transcript_links_dropped
        ));
    }
    if report.media_pending > 0 {
        lines.push(format!(
            "  Media rows queued for download (another file holds their path in the target): {}",
            report.media_pending
        ));
    }
    match &report.media {
        None => lines
            .push("  Media files: not copied (no source media folder; pass --source-media)".into()),
        Some(m) => lines.extend([
            format!("  Media files copied: {}", m.files),
            format!("  Shared files copied: {}", m.blobs),
            format!("  Links created: {}", m.links),
            format!("  Already in the target: {}", m.present),
            format!("  Missing in the source folder: {}", m.missing),
            format!(
                "  Avatar files copied: {} (already there: {}, target's own kept: {})",
                m.avatars, m.avatars_present, m.avatars_kept
            ),
            format!(
                "  Custom emoji files copied: {} (already there: {})",
                m.emoji, m.emoji_present
            ),
            format!("  Size: {:.1} MB", m.bytes as f64 / 1048576.0),
        ]),
    }
    lines
}
