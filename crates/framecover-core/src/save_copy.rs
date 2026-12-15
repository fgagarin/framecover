//! Copy-first saving (port of `core/save_copy.py`).
//!
//! The source video is never modified. It is copied to the OS temporary
//! directory, where the thumbnail is written into it; only the finished file
//! is then copied to the destination, so nothing else ever appears there:
//!
//! * an existing destination is replaced only with `overwrite`; without it the
//!   destination is created exclusively, so a racing file is never clobbered;
//! * a replaced file waits in the temporary directory and is put back if
//!   anything goes wrong (or retained there and reported).
//!
//! Unlike the Python version (and FrameCover up to 0.7.0), no receipt is kept
//! next to the copy, so saving the same copy again also needs `overwrite`.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Instant;

use image::RgbImage;
use log::warn;
use sha2::{Digest, Sha256};

use crate::models::{ApplyError, ApplyResult, ProgressFn, VideoFile};
use crate::thumbnail_writer::ThumbnailWriter;

/// Suggested copy destination: `<stem>-thumbnail<ext>` next to `source`.
///
/// The UI also applies this to a conflicting destination for its
/// "Add another suffix" choice (`a-thumbnail.mp4` → `a-thumbnail-thumbnail.mp4`).
pub fn default_copy_path(source: &Path) -> PathBuf {
    let stem = source
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let suffix = source
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    source.with_file_name(format!("{stem}-thumbnail{suffix}"))
}

/// Alias of [`default_copy_path`] for the "Add another suffix" conflict choice.
pub fn next_copy_path(destination: &Path) -> PathBuf {
    default_copy_path(destination)
}

/// Receipt that versions up to 0.7.0 kept next to each copy.
fn legacy_receipt_path(destination: &Path) -> PathBuf {
    let name = destination
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    destination.with_file_name(format!(".{name}.video-thumbnailer.json"))
}

/// Write a thumbnail to a staged copy, publishing only a successful result.
///
/// Existing outputs require explicit `overwrite`. Blocking: call from a worker thread.
/// Expected filesystem and writer failures are returned, never panicked.
pub fn save_copy(
    writer: &dyn ThumbnailWriter,
    video: &VideoFile,
    thumbnail: &RgbImage,
    destination: &Path,
    overwrite: bool,
    position_ms: Option<u64>,
    on_progress: Option<ProgressFn>,
) -> ApplyResult {
    save_copy_with(
        &RealOps,
        writer,
        video,
        thumbnail,
        destination,
        overwrite,
        position_ms,
        on_progress,
    )
}

// ---------------------------------------------------------------------------
// Filesystem seam (the Python tests monkeypatch these functions)
// ---------------------------------------------------------------------------

pub(crate) trait SaveOps {
    fn copy_file(&self, from: &Path, to: &Path) -> io::Result<()> {
        copy_file(from, to)
    }
    fn link(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::hard_link(from, to)
    }
    fn copy_stream(&self, from: &mut File, to: &mut File) -> io::Result<()> {
        io::copy(from, to).map(drop)
    }
}

struct RealOps;

impl SaveOps for RealOps {}

fn digest(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// `shutil.copyfile`: contents only (no permission bits, unlike `fs::copy`).
fn copy_file(from: &Path, to: &Path) -> io::Result<()> {
    let mut src = File::open(from)?;
    let mut dst = File::create(to)?;
    io::copy(&mut src, &mut dst).map(drop)
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Python exception classes the save flow distinguishes.
#[derive(Debug)]
enum SaveError {
    /// `FileExistsError` raised by the flow itself.
    Exists(String),
    Io(io::Error),
}

impl From<io::Error> for SaveError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl std::fmt::Display for SaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exists(m) => f.write_str(m),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

fn is_permission_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied
        || (cfg!(windows) && matches!(err.raw_os_error(), Some(32 | 33)))
}

fn error_code(err: &SaveError) -> ApplyError {
    match err {
        SaveError::Exists(_) => ApplyError::DestinationExists,
        SaveError::Io(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            ApplyError::DestinationExists
        }
        SaveError::Io(e) if is_permission_error(e) => ApplyError::FileNotWritable,
        SaveError::Io(e) if e.kind() == io::ErrorKind::StorageFull => ApplyError::DiskFull,
        SaveError::Io(_) => ApplyError::Unexpected,
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn is_symlink(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
}

/// `Path.resolve()` (non-strict).
fn resolve(path: &Path) -> PathBuf {
    if let Ok(p) = std::fs::canonicalize(path) {
        return p;
    }
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    match (abs.parent(), abs.file_name()) {
        (Some(parent), Some(name)) => std::fs::canonicalize(parent)
            .map(|p| p.join(name))
            .unwrap_or(abs),
        _ => abs,
    }
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let (ma, mb) = (std::fs::metadata(a)?, std::fs::metadata(b)?);
    Ok(ma.dev() == mb.dev() && ma.ino() == mb.ino())
}

#[cfg(windows)]
fn same_file(a: &Path, b: &Path) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    fn id(path: &Path) -> io::Result<(u32, u32, u32)> {
        let file = File::open(path)?;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: valid open handle and a properly sized out-structure.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ))
    }
    Ok(id(a)? == id(b)?)
}

#[cfg(not(any(unix, windows)))]
fn same_file(a: &Path, b: &Path) -> io::Result<bool> {
    Ok(std::fs::canonicalize(a)? == std::fs::canonicalize(b)?)
}

fn refuse_source_alias(source: &Path, destination: &Path) -> Result<(), SaveError> {
    if is_symlink(destination)
        || resolve(source) == resolve(destination)
        || (destination.exists() && same_file(source, destination)?)
    {
        return Err(SaveError::Exists(
            "Destination must not alias the source or be a symlink.".to_owned(),
        ));
    }
    Ok(())
}

/// Hardlink errors meaning "this filesystem cannot hardlink" (FAT/exFAT,
/// cross-device, missing privilege): EOPNOTSUPP/ENOTSUP/ENOSYS/EPERM/EXDEV,
/// Windows 1 (invalid function), 50 (not supported), 1314 (privilege).
/// On Android SELinux denies apps `link()` everywhere with EACCES.
fn hardlink_unsupported(err: &io::Error) -> bool {
    use io::ErrorKind::{CrossesDevices, Unsupported};
    if matches!(err.kind(), Unsupported | CrossesDevices) {
        return true;
    }
    if cfg!(windows) {
        matches!(err.raw_os_error(), Some(1 | 50 | 1314))
    } else if cfg!(target_os = "android") {
        matches!(err.raw_os_error(), Some(1 | 13))
    } else {
        // EPERM is 1 on every Unix; ENOSYS/EOPNOTSUPP map to `Unsupported`.
        matches!(err.raw_os_error(), Some(1))
    }
}

/// Publish `source` at `destination` without clobbering an existing file:
/// a hardlink, or an exclusive copy where the filesystem cannot hardlink.
pub(crate) fn publish_without_clobbering(source: &Path, destination: &Path) -> io::Result<()> {
    publish_exclusive(&RealOps, source, destination)
}

fn publish_exclusive(ops: &dyn SaveOps, source: &Path, destination: &Path) -> io::Result<()> {
    match ops.link(source, destination) {
        Ok(()) => return Ok(()),
        Err(err) => {
            if !hardlink_unsupported(&err) || is_symlink(source) || !source.is_file() {
                return Err(err);
            }
        }
    }

    // FAT/exFAT cannot publish via hardlink. Exclusive creation still prevents
    // clobbering; unlike a hardlink, readers can see the copy before completion.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut output = options.open(destination)?;
    let copied = (|| -> io::Result<()> {
        let mut original = File::open(source)?;
        ops.copy_stream(&mut original, &mut output)?;
        output.sync_all()
    })();
    // A pathname cleanup could delete a concurrent writer's replacement, so a
    // partial output is retained and reported instead.
    copied.map_err(|exc| {
        io::Error::new(
            exc.kind(),
            format!(
                "Copy failed; possible incomplete output retained at: {}. {exc}",
                destination.display()
            ),
        )
    })
}

/// Publish `staged`, a finished file in the OS temporary directory, at
/// `destination`. `source` is the original video, which is never replaced.
///
/// Nothing but `destination` itself is created in its directory: no staging
/// file and no receipt. The contents are always copied rather than moved, as
/// the temporary directory is often on another volume and a moved file would
/// keep that directory's private permissions. With `overwrite`, the previous
/// file waits in the temporary directory and is put back if the copy fails.
pub fn publish_from_temp(
    source: &Path,
    staged: &Path,
    destination: &Path,
    overwrite: bool,
) -> Result<(), (ApplyError, String)> {
    publish_from_temp_with(&RealOps, source, staged, destination, overwrite)
        .map_err(|err| (error_code(&err), err.to_string()))
}

fn publish_from_temp_with(
    ops: &dyn SaveOps,
    source: &Path,
    staged: &Path,
    destination: &Path,
    overwrite: bool,
) -> Result<(), SaveError> {
    refuse_source_alias(source, destination)?;
    if !overwrite || !destination.exists() {
        return Ok(copy_to_new_file(ops, staged, destination)?);
    }

    let backup_directory = tempfile::Builder::new()
        .prefix("framecover-backup-")
        .tempdir()?;
    let backup = backup_directory
        .path()
        .join(destination.file_name().unwrap_or_default());
    move_file(destination, &backup)?;
    if let Err(err) = copy_to_new_file(ops, staged, destination) {
        // A file another program created there meanwhile is not ours to replace.
        let restored = if destination.exists() {
            Err(io::Error::from(io::ErrorKind::AlreadyExists))
        } else {
            move_file(&backup, destination)
        };
        let Err(restore_err) = restored else {
            return Err(err.into());
        };
        let _ = backup_directory.keep();
        warn!(
            "Previous destination retained at {}: {restore_err}",
            backup.display()
        );
        return Err(SaveError::Io(io::Error::new(
            err.kind(),
            format!(
                "{err} Previous destination retained at: {}",
                backup.display()
            ),
        )));
    }
    // Left by an older version for the replaced file; nothing reads it.
    let _ = std::fs::remove_file(legacy_receipt_path(destination));
    Ok(())
}

/// Copy `from` to `to`, which must not exist; a partial copy is removed.
fn copy_to_new_file(ops: &dyn SaveOps, from: &Path, to: &Path) -> io::Result<()> {
    let mut input = File::open(from)?;
    let mut output = File::create_new(to)?;
    let copied = ops
        .copy_stream(&mut input, &mut output)
        .and_then(|()| output.sync_all());
    drop(output);
    if copied.is_err()
        && let Err(err) = std::fs::remove_file(to)
    {
        warn!("Could not remove incomplete {}: {err}", to.display());
    }
    copied
}

/// Rename, or copy and delete across volumes. `from` survives any failure.
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    let moved = std::fs::copy(from, to).and_then(|_| std::fs::remove_file(from));
    if moved.is_err() && from.exists() {
        let _ = std::fs::remove_file(to);
    }
    moved
}

/// Run `f` as a progress stage (start/finish reported even on error).
fn stage<T>(on_progress: &mut Option<ProgressFn>, name: &str, f: impl FnOnce() -> T) -> T {
    let Some(cb) = on_progress.as_mut() else {
        return f();
    };
    let started = Instant::now();
    cb(name, None);
    let out = f();
    if let Some(cb) = on_progress.as_mut() {
        cb(name, Some(started.elapsed().as_secs_f64()));
    }
    out
}

// ---------------------------------------------------------------------------
// Flow
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(crate) fn save_copy_with(
    ops: &dyn SaveOps,
    writer: &dyn ThumbnailWriter,
    video: &VideoFile,
    thumbnail: &RgbImage,
    destination: &Path,
    overwrite: bool,
    position_ms: Option<u64>,
    mut on_progress: Option<ProgressFn>,
) -> ApplyResult {
    let started = Instant::now();
    let output = std::path::absolute(destination).unwrap_or_else(|_| destination.to_path_buf());
    let mut result = run_flow(
        ops,
        writer,
        video,
        thumbnail,
        &output,
        overwrite,
        position_ms,
        &mut on_progress,
    )
    .unwrap_or_else(|err| ApplyResult::failure(error_code(&err), err.to_string()));
    result.elapsed_ms = started.elapsed().as_millis() as u64;
    result
}

#[allow(clippy::too_many_arguments)]
fn run_flow(
    ops: &dyn SaveOps,
    writer: &dyn ThumbnailWriter,
    video: &VideoFile,
    thumbnail: &RgbImage,
    output: &Path,
    overwrite: bool,
    position_ms: Option<u64>,
    on_progress: &mut Option<ProgressFn>,
) -> Result<ApplyResult, SaveError> {
    let source = video.path.as_path();
    refuse_source_alias(source, output)?;
    if output.exists() && !overwrite {
        return Err(SaveError::Exists(format!(
            "Destination already exists: {}",
            output.display()
        )));
    }

    // Removed with everything in it when dropped. The writer puts its own
    // temporary files next to the video it edits, so also in here.
    let staging = tempfile::Builder::new().prefix("framecover-").tempdir()?;
    let mut staged_path = staging.path().join(output.file_name().unwrap_or_default());
    if staged_path.extension().is_none()
        && let Some(extension) = source.extension()
    {
        staged_path.set_extension(extension);
    }
    stage(on_progress, "Copying source video", || {
        let source_digest = digest(source)?;
        ops.copy_file(source, &staged_path)?;
        if digest(&staged_path)? != source_digest {
            return Err(SaveError::Io(io::Error::other(
                "Source changed while copying; please try again.",
            )));
        }
        Ok(())
    })?;

    let staged = VideoFile {
        path: staged_path,
        is_writable: true,
        ..video.clone()
    };
    let mut result = writer.write(
        &staged,
        thumbnail,
        position_ms,
        on_progress.as_mut().map(|cb| &mut **cb as ProgressFn<'_>),
    );
    result.output_path = None;
    if result.success {
        stage(on_progress, "Saving the copy", || {
            publish_from_temp_with(ops, source, &staged.path, output, overwrite)
        })?;
        result.output_path = Some(output.to_path_buf());
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
