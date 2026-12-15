//! Port of `tests/unit/test_save_copy.py`, without its receipt and backup
//! cases. The filesystem calls the Python tests monkeypatch are hooks on the
//! [`SaveOps`] seam.

use std::cell::RefCell;
use std::io::Write;
use std::rc::Rc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::models::VideoFormat;

type PathHook = Box<dyn Fn(&Path, &Path) -> io::Result<()>>;
type StreamHook = Box<dyn Fn(&mut File, &mut File) -> io::Result<()>>;
type Events = Rc<RefCell<Vec<(String, Option<f64>)>>>;

#[derive(Default)]
struct Hooks {
    link: Option<PathHook>,
    copy_file: Option<PathHook>,
    copy_stream: Option<StreamHook>,
}

impl SaveOps for Hooks {
    fn copy_file(&self, from: &Path, to: &Path) -> io::Result<()> {
        match &self.copy_file {
            Some(h) => h(from, to),
            None => copy_file(from, to),
        }
    }
    fn link(&self, from: &Path, to: &Path) -> io::Result<()> {
        match &self.link {
            Some(h) => h(from, to),
            None => std::fs::hard_link(from, to),
        }
    }
    fn copy_stream(&self, from: &mut File, to: &mut File) -> io::Result<()> {
        match &self.copy_stream {
            Some(h) => h(from, to),
            None => io::copy(from, to).map(drop),
        }
    }
}

type WriteFn = Box<dyn FnMut(&VideoFile) -> ApplyResult + Send>;

struct FakeWriter {
    write: Mutex<WriteFn>,
    calls: AtomicUsize,
    last_position: Mutex<Option<u64>>,
}

impl FakeWriter {
    fn set(&self, f: impl FnMut(&VideoFile) -> ApplyResult + Send + 'static) {
        *self.write.lock().unwrap() = Box::new(f);
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ThumbnailWriter for FakeWriter {
    fn write(
        &self,
        video: &VideoFile,
        _thumbnail: &RgbImage,
        position_ms: Option<u64>,
        _on_progress: Option<ProgressFn<'_>>,
    ) -> ApplyResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.last_position.lock().unwrap() = position_ms;
        (self.write.lock().unwrap())(video)
    }
    fn reencode_reason(&self, _video: &VideoFile) -> Option<String> {
        None
    }
}

struct Setup {
    _dir: tempfile::TempDir,
    dir: PathBuf,
    source: PathBuf,
    destination: PathBuf,
    video: VideoFile,
    thumbnail: RgbImage,
    writer: FakeWriter,
}

fn default_write(
    source: PathBuf,
    destination: PathBuf,
) -> impl FnMut(&VideoFile) -> ApplyResult + Send {
    move |staged| {
        let path = &staged.path;
        assert_ne!(path.parent(), destination.parent());
        assert!(path.starts_with(std::env::temp_dir()));
        assert_eq!(path.extension().unwrap(), "mp4");
        assert!(path != &source && path != &destination);
        assert_eq!(
            std::fs::read(path).unwrap(),
            std::fs::read(&source).unwrap()
        );
        assert!(staged.is_writable);
        std::fs::write(path, b"modified video contents").unwrap();
        ApplyResult {
            success: true,
            duration_shift_ms: 40,
            ..ApplyResult::default()
        }
    }
}

fn setup() -> Setup {
    let tmp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(tmp.path()).unwrap();
    let source = dir.join("source.mp4");
    std::fs::write(&source, b"original video contents").unwrap();
    let destination = dir.join("saved.mp4");
    let video = VideoFile {
        path: source.clone(),
        format: VideoFormat::Mp4,
        duration_ms: 5000,
        width: 320,
        height: 240,
        existing_thumbnail: None,
        is_writable: false,
        frame_step_ms: 40,
        thumbnail_frame_number: None,
        thumbnail_position_ms: None,
    };
    let writer = FakeWriter {
        write: Mutex::new(Box::new(default_write(source.clone(), destination.clone()))),
        calls: AtomicUsize::new(0),
        last_position: Mutex::new(None),
    };
    Setup {
        _dir: tmp,
        dir,
        source,
        destination,
        video,
        thumbnail: RgbImage::new(10, 10),
        writer,
    }
}

impl Setup {
    fn save_with(
        &self,
        ops: &dyn SaveOps,
        overwrite: bool,
        position_ms: Option<u64>,
    ) -> ApplyResult {
        save_copy_with(
            ops,
            &self.writer,
            &self.video,
            &self.thumbnail,
            &self.destination,
            overwrite,
            position_ms,
            None,
        )
    }
    fn save(&self) -> ApplyResult {
        self.save_with(&Hooks::default(), false, None)
    }
    fn save_overwrite(&self) -> ApplyResult {
        self.save_with(&Hooks::default(), true, None)
    }
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

fn read(p: &Path) -> Vec<u8> {
    std::fs::read(p).unwrap()
}

fn eopnotsupp() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "Hard links are not supported")
}

fn enospc() -> io::Error {
    io::Error::new(io::ErrorKind::StorageFull, "disk full")
}

#[test]
fn success_preserves_source_and_creates_only_the_copy() {
    let s = setup();
    let result = s.save_with(&Hooks::default(), false, Some(120));
    assert!(result.success, "{:?}", result.error_message);
    assert_eq!(result.output_path.as_deref(), Some(s.destination.as_path()));
    assert_eq!(result.duration_shift_ms, 40);
    assert_eq!(read(&s.destination), b"modified video contents");
    assert_eq!(read(&s.source), b"original video contents");
    assert_eq!(*s.writer.last_position.lock().unwrap(), Some(120));
    assert_eq!(s.names(), ["saved.mp4", "source.mp4"]);

    // An earlier copy is an existing file like any other.
    let repeated = s.save();
    assert_eq!(repeated.error_code, Some(ApplyError::DestinationExists));
    assert_eq!(s.writer.calls(), 1);
    assert!(s.save_overwrite().success);
    assert_eq!(s.names(), ["saved.mp4", "source.mp4"]);
}

#[test]
fn failed_write_leaves_source_and_destination_intact() {
    for existing in [false, true] {
        let s = setup();
        if existing {
            std::fs::write(&s.destination, b"unrelated output").unwrap();
        }
        s.writer.set(|video| {
            std::fs::write(&video.path, b"partial mutation").unwrap();
            ApplyResult::failure(ApplyError::FfmpegError, "writer failed")
        });
        let result = s.save_overwrite();
        assert!(!result.success);
        assert_eq!(result.output_path, None);
        assert_eq!(result.error_code, Some(ApplyError::FfmpegError));
        assert_eq!(read(&s.source), b"original video contents");
        if existing {
            assert_eq!(read(&s.destination), b"unrelated output");
            assert_eq!(s.names(), ["saved.mp4", "source.mp4"]);
        } else {
            assert!(!s.destination.exists());
            assert_eq!(s.names(), ["source.mp4"]);
        }
    }
}

#[test]
fn existing_output_requires_explicit_overwrite() {
    let s = setup();
    std::fs::write(&s.destination, b"unrelated output").unwrap();
    let result = s.save();
    assert!(!result.success);
    assert_eq!(result.error_code, Some(ApplyError::DestinationExists));
    assert_eq!(read(&s.destination), b"unrelated output");
    assert_eq!(s.writer.calls(), 0);
    assert!(s.save_overwrite().success);
    assert_eq!(read(&s.destination), b"modified video contents");
    assert_eq!(read(&s.source), b"original video contents");
}

#[test]
fn refuses_source_aliases() {
    for alias in ["same", "hardlink", "symlink", "relative"] {
        for overwrite in [false, true] {
            let s = setup();
            let destination = match alias {
                "same" => s.source.clone(),
                "relative" => s.dir.join(".").join("source.mp4"),
                "hardlink" => {
                    std::fs::hard_link(&s.source, &s.destination).unwrap();
                    s.destination.clone()
                }
                _ => {
                    #[cfg(unix)]
                    let made = std::os::unix::fs::symlink(&s.source, &s.destination);
                    #[cfg(windows)]
                    let made = std::os::windows::fs::symlink_file(&s.source, &s.destination);
                    if made.is_err() {
                        eprintln!("symlinks not permitted; skipping symlink alias");
                        continue;
                    }
                    s.destination.clone()
                }
            };
            let result = save_copy(
                &s.writer,
                &s.video,
                &s.thumbnail,
                &destination,
                overwrite,
                None,
                None,
            );
            assert_eq!(
                result.error_code,
                Some(ApplyError::DestinationExists),
                "{alias} overwrite={overwrite}"
            );
            assert_eq!(read(&s.source), b"original video contents");
            assert_eq!(s.writer.calls(), 0);
        }
    }
}

#[test]
fn no_clobber_publication_catches_racing_destination() {
    let s = setup();
    let mut inner = default_write(s.source.clone(), s.destination.clone());
    let dest = s.destination.clone();
    s.writer.set(move |v| {
        let r = inner(v);
        std::fs::write(&dest, b"racing output").unwrap();
        r
    });
    let result = s.save();
    assert_eq!(result.error_code, Some(ApplyError::DestinationExists));
    assert_eq!(read(&s.destination), b"racing output");
    assert_eq!(s.names().len(), 2);
}

#[test]
fn copy_failure_cleans_staging_file() {
    let s = setup();
    let hooks = Hooks {
        copy_file: Some(Box::new(|_, _| Err(enospc()))),
        ..Hooks::default()
    };
    let result = s.save_with(&hooks, false, None);
    assert_eq!(result.error_code, Some(ApplyError::DiskFull));
    assert!(!s.destination.exists());
    assert_eq!(s.names(), ["source.mp4"]);
    assert_eq!(s.writer.calls(), 0);
}

#[test]
fn progress_starts_before_copying() {
    let s = setup();
    let events: Events = Rc::default();
    let (e1, e2) = (events.clone(), events.clone());
    let last = |events: &Events| events.borrow().last().cloned().unwrap();
    let hooks = Hooks {
        copy_file: Some(Box::new(move |a, b| {
            assert_eq!(last(&e1), ("Copying source video".to_owned(), None));
            copy_file(a, b)
        })),
        copy_stream: Some(Box::new(move |a, b| {
            assert_eq!(last(&e2), ("Saving the copy".to_owned(), None));
            io::copy(a, b).map(drop)
        })),
        ..Hooks::default()
    };
    let sink = events.clone();
    let mut cb =
        move |name: &str, elapsed: Option<f64>| sink.borrow_mut().push((name.to_owned(), elapsed));
    let result = save_copy_with(
        &hooks,
        &s.writer,
        &s.video,
        &s.thumbnail,
        &s.destination,
        false,
        None,
        Some(&mut cb),
    );
    assert!(result.success);
    let events = events.borrow();
    let started: Vec<&str> = events
        .iter()
        .filter(|(_, e)| e.is_none())
        .map(|(n, _)| n.as_str())
        .collect();
    assert_eq!(started, ["Copying source video", "Saving the copy"]);
    assert!(events.iter().all(|(_, e)| e.is_none_or(|e| e >= 0.0)));
}

// ---------------------------------------------------------------------------
// publish_exclusive (used by the converter)
// ---------------------------------------------------------------------------

#[test]
fn unsupported_hardlinks_use_exclusive_copy() {
    for failure in [
        eopnotsupp as fn() -> io::Error,
        || io::Error::from(io::ErrorKind::CrossesDevices),
        || io::Error::from_raw_os_error(if cfg!(windows) { 1314 } else { 1 }),
    ] {
        let s = setup();
        let hooks = Hooks {
            link: Some(Box::new(move |_, _| Err(failure()))),
            ..Hooks::default()
        };
        publish_exclusive(&hooks, &s.source, &s.destination).unwrap();
        assert_eq!(read(&s.destination), b"original video contents");
        // An existing (racing) file is never clobbered.
        std::fs::write(&s.destination, b"racing output").unwrap();
        let err = publish_exclusive(&hooks, &s.source, &s.destination).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(read(&s.destination), b"racing output");
    }
}

#[test]
fn other_link_errors_are_not_treated_as_unsupported() {
    let s = setup();
    let hooks = Hooks {
        link: Some(Box::new(|_, _| {
            Err(io::Error::from(io::ErrorKind::AlreadyExists))
        })),
        ..Hooks::default()
    };
    assert!(publish_exclusive(&hooks, &s.source, &s.destination).is_err());
    assert!(!s.destination.exists());
}

#[test]
fn exclusive_copy_failure_retains_and_reports_partial_output() {
    let s = setup();
    let hooks = Hooks {
        link: Some(Box::new(|_, _| Err(eopnotsupp()))),
        copy_stream: Some(Box::new(|_, out| {
            out.write_all(b"partial")?;
            Err(enospc())
        })),
        ..Hooks::default()
    };
    let err = publish_exclusive(&hooks, &s.source, &s.destination).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::StorageFull);
    assert!(
        err.to_string()
            .contains(&s.destination.display().to_string())
    );
    assert_eq!(read(&s.destination), b"partial");
}

#[test]
fn copy_paths() {
    assert_eq!(
        default_copy_path(Path::new("/v/a.b.mp4")),
        Path::new("/v/a.b-thumbnail.mp4")
    );
    assert_eq!(
        next_copy_path(Path::new("/v/a-thumbnail.mp4")),
        Path::new("/v/a-thumbnail-thumbnail.mp4")
    );
    assert_eq!(
        default_copy_path(Path::new("/v/noext")),
        Path::new("/v/noext-thumbnail")
    );
}

// ---------------------------------------------------------------------------
// publish_from_temp
// ---------------------------------------------------------------------------

fn staged_elsewhere() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let staged = dir.path().join("saved.mp4");
    std::fs::write(&staged, b"finished mp4").unwrap();
    (dir, staged)
}

#[test]
fn publish_from_temp_creates_only_the_destination() {
    let s = setup();
    let (_dir, staged) = staged_elsewhere();
    publish_from_temp(&s.source, &staged, &s.destination, false).unwrap();
    assert_eq!(read(&s.destination), b"finished mp4");
    assert_eq!(s.names(), ["saved.mp4", "source.mp4"]);

    let (code, _) = publish_from_temp(&s.source, &staged, &s.destination, false).unwrap_err();
    assert_eq!(code, ApplyError::DestinationExists);
}

#[test]
fn publish_from_temp_overwrites_and_drops_the_stale_receipt() {
    let s = setup();
    let (_dir, staged) = staged_elsewhere();
    std::fs::write(&s.destination, b"old").unwrap();
    std::fs::write(legacy_receipt_path(&s.destination), b"{}").unwrap();
    publish_from_temp(&s.source, &staged, &s.destination, true).unwrap();
    assert_eq!(read(&s.destination), b"finished mp4");
    assert_eq!(s.names(), ["saved.mp4", "source.mp4"]);
}

#[test]
fn publish_from_temp_failure_leaves_no_partial_and_restores_the_old_file() {
    let s = setup();
    let (_dir, staged) = staged_elsewhere();
    let ops = Hooks {
        copy_stream: Some(Box::new(|_, to| {
            to.write_all(b"partial")?;
            Err(enospc())
        })),
        ..Hooks::default()
    };
    let publish = |overwrite| {
        publish_from_temp_with(&ops, &s.source, &staged, &s.destination, overwrite).unwrap_err()
    };
    assert_eq!(error_code(&publish(false)), ApplyError::DiskFull);
    assert_eq!(s.names(), ["source.mp4"]);

    std::fs::write(&s.destination, b"old").unwrap();
    assert_eq!(error_code(&publish(true)), ApplyError::DiskFull);
    assert_eq!(read(&s.destination), b"old");
    assert_eq!(s.names(), ["saved.mp4", "source.mp4"]);
}

#[test]
fn publish_from_temp_never_replaces_the_source() {
    let s = setup();
    let (_dir, staged) = staged_elsewhere();
    assert!(publish_from_temp(&s.source, &staged, &s.source, true).is_err());
    assert_eq!(read(&s.source), b"original video contents");
}
