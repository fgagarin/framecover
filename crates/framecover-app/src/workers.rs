//! Off-UI-thread jobs (port of `ui/worker.py`).
//!
//! Each `run_*` function is the body of one Python `QRunnable`; they are
//! plain functions over the service traits so they can be tested with
//! fakes. [`spawn_guarded`] runs a body on a background thread, turning a
//! panic into an error string (so it surfaces in the error dialog instead
//! of killing the app) and hands the outcome back to the UI thread.

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::time::Instant;

use framecover_core::frame_stream::FrameSource;
use framecover_core::save_copy::publish_from_temp;
use framecover_core::{ApplyError, ApplyResult, Error, UpdateInfo, VideoFile};
use image::RgbImage;

use crate::error_report::error_details;
use crate::services::{Services, UpdateChecker, VideoConverter};

thread_local! {
    static GUARDED: Cell<bool> = const { Cell::new(false) };
    static LAST_PANIC: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// True while the current thread runs inside [`guarded`]; the global panic
/// hook then records the panic instead of opening the unhandled-error dialog.
pub fn in_guarded_section() -> bool {
    GUARDED.with(Cell::get)
}

/// Called by the panic hook to hand the formatted panic to [`guarded`].
pub fn record_panic(details: String) {
    LAST_PANIC.with(|slot| *slot.borrow_mut() = Some(details));
}

/// Run `f`, converting a panic into `Err(details)`.
pub fn guarded<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    let previous = GUARDED.with(|g| g.replace(true));
    let result = catch_unwind(AssertUnwindSafe(f));
    GUARDED.with(|g| g.set(previous));
    result.map_err(|payload| {
        LAST_PANIC
            .with(|slot| slot.borrow_mut().take())
            .unwrap_or_else(|| panic_message(&*payload))
    })
}

/// Text of a panic payload.
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic with a non-string payload".to_owned()
    }
}

/// Run `job` on a new named thread; `done` receives its outcome (or the
/// panic details) on that thread and is expected to post it to the UI.
pub fn spawn_guarded<T: 'static>(
    name: &str,
    job: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(Result<T, String>) + Send + 'static,
) {
    let spawned = std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            done(guarded(job));
        });
    if let Err(err) = spawned {
        log::error!("could not start worker thread {name}: {err}");
    }
}

fn details(err: &Error) -> String {
    log::error!("Video operation failed: {err}");
    error_details(err)
}

/// Outcome of loading a video.
#[derive(Debug)]
pub enum LoadOutcome {
    Loaded(Box<VideoFile>),
    /// The container is not supported for editing; offer conversion.
    Unsupported(PathBuf),
    Failed(String),
}

pub fn run_load(services: &Services, path: &Path) -> LoadOutcome {
    match services.loader.load(path) {
        Ok(video) => LoadOutcome::Loaded(Box::new(video)),
        Err(Error::UnsupportedFormat(_)) => LoadOutcome::Unsupported(path.to_owned()),
        Err(err) => LoadOutcome::Failed(details(&err)),
    }
}

/// The preview frame nearest to `position_ms` from the video's frame source.
pub fn run_frame_at(source: &mut dyn FrameSource, position_ms: u64) -> Result<RgbImage, String> {
    source.frame_at(position_ms).map_err(|e| details(&e))
}

/// An image file composed into a `width`x`height` video frame, fitted and
/// cropped (both are prepared so switching between them is instant).
pub fn run_load_image(
    path: &Path,
    width: u32,
    height: u32,
) -> Result<(RgbImage, RgbImage), String> {
    use framecover_core::imaging::{ImageFit, compose, load_image};
    let image = load_image(path).map_err(|e| details(&e))?;
    Ok(std::thread::scope(|scope| {
        let crop = scope.spawn(|| compose(&image, width, height, ImageFit::Crop));
        let fit = compose(&image, width, height, ImageFit::Fit);
        (
            fit,
            crop.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
        )
    }))
}

pub fn run_convert(
    converter: &dyn VideoConverter,
    source: &Path,
    destination: &Path,
    on_progress: &mut dyn FnMut(&str),
) -> Result<PathBuf, String> {
    converter
        .convert(source, destination, true, on_progress)
        .map_err(|e| details(&e))
}

/// Message shown when the update check fails for an unexpected reason.
pub const UNEXPECTED_UPDATE_FAILURE: &str = "Something went wrong while looking for updates. \
FrameCover keeps working normally; click the update indicator to try again.";

pub fn run_update_check(
    checker: &dyn UpdateChecker,
    current_version: &str,
) -> Result<UpdateInfo, String> {
    match checker.check(current_version) {
        Ok(info) => Ok(info),
        Err(Error::UpdateCheck(message)) => Err(message),
        Err(err) => {
            log::error!("Unexpected update check failure: {err}");
            Err(UNEXPECTED_UPDATE_FAILURE.to_owned())
        }
    }
}

/// A save request: in place when `destination` is `None`, else a copy
/// (converted to MP4 first when `as_mp4`).
#[derive(Debug, Clone)]
pub struct SaveJob {
    pub video: std::sync::Arc<VideoFile>,
    pub thumbnail: std::sync::Arc<RgbImage>,
    pub position_ms: Option<u64>,
    pub destination: Option<PathBuf>,
    pub overwrite: bool,
    pub as_mp4: bool,
}

pub const CACHE_STAGE: &str = "Refreshing thumbnail cache";
pub const CONVERT_STAGE: &str = "Converting to MP4";
pub const PUBLISH_STAGE: &str = "Saving the MP4";

/// "Save as MP4": convert the source and write the thumbnail in the OS
/// temporary directory, then copy the finished MP4 to `destination`, the only
/// file created there. The source is never modified.
fn run_save_as_mp4(
    services: &Services,
    job: &SaveJob,
    destination: &Path,
    on_progress: &mut dyn FnMut(&str, Option<f64>),
) -> ApplyResult {
    // Fail before the (possibly long) conversion; the conflict dialog then
    // asks whether to overwrite or pick another name.
    if !job.overwrite && destination.exists() {
        return ApplyResult::failure(
            ApplyError::DestinationExists,
            format!("{} already exists.", destination.display()),
        );
    }
    let started = Instant::now();
    // Removed with everything in it when dropped. The thumbnail writer puts
    // its own temporary files next to the video it edits, so also in here.
    let staging = match tempfile::Builder::new().prefix("framecover-").tempdir() {
        Ok(dir) => dir,
        Err(err) => {
            return ApplyResult::failure(
                ApplyError::Unexpected,
                format!("Could not create a temporary directory: {err}"),
            );
        }
    };
    let staged = staging
        .path()
        .join(destination.file_name().unwrap_or_default());
    on_progress(CONVERT_STAGE, None);
    let converted = services
        .converter
        .convert(&job.video.path, &staged, true, &mut |_| {})
        .and_then(|path| services.loader.load(&path));
    let video = match converted {
        Err(err) => {
            let code = match err {
                Error::NoVideoStream(_) => ApplyError::NoVideoStream,
                Error::Conversion(_) => ApplyError::FfmpegError,
                _ => ApplyError::Unexpected,
            };
            return ApplyResult::failure(code, details(&err));
        }
        Ok(video) => video,
    };
    on_progress(CONVERT_STAGE, Some(started.elapsed().as_secs_f64()));

    let mut result = services.writer.write(
        &video,
        &job.thumbnail,
        job.position_ms,
        Some(&mut *on_progress),
    );
    if result.success {
        let publishing = Instant::now();
        on_progress(PUBLISH_STAGE, None);
        match publish_from_temp(&job.video.path, &video.path, destination, job.overwrite) {
            Ok(()) => result.output_path = Some(destination.to_owned()),
            Err((code, message)) => result = ApplyResult::failure(code, message),
        }
        on_progress(PUBLISH_STAGE, Some(publishing.elapsed().as_secs_f64()));
    }
    result.elapsed_ms = started.elapsed().as_millis() as u64;
    result
}

/// Embed the thumbnail (in place or as a copy), then refresh the
/// file-manager cache on success.
pub fn run_apply(
    services: &Services,
    job: &SaveJob,
    on_progress: &mut dyn FnMut(&str, Option<f64>),
) -> ApplyResult {
    let result = match &job.destination {
        Some(destination) if job.as_mp4 => run_save_as_mp4(services, job, destination, on_progress),
        None => services.writer.write(
            &job.video,
            &job.thumbnail,
            job.position_ms,
            Some(&mut *on_progress),
        ),
        Some(destination) => services.copier.save_copy(
            services.writer.as_ref(),
            &job.video,
            &job.thumbnail,
            destination,
            job.overwrite,
            job.position_ms,
            Some(&mut *on_progress),
        ),
    };
    if result.success {
        let started = Instant::now();
        on_progress(CACHE_STAGE, None);
        let path = result.output_path.as_deref().unwrap_or(&job.video.path);
        services.invalidator.invalidate(path, Some(&job.thumbnail));
        on_progress(CACHE_STAGE, Some(started.elapsed().as_secs_f64()));
    }
    result
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::filmstrip::tests::video;
    use crate::services::fakes::*;
    use framecover_core::{ApplyError, UpdateStatus};
    use std::sync::Arc;

    pub(crate) struct Fakes {
        pub writer: Arc<FakeWriter>,
        pub copier: Arc<FakeCopier>,
        pub invalidator: Arc<FakeInvalidator>,
    }

    struct NullDesktop;
    impl crate::services::Desktop for NullDesktop {
        fn reveal_in_file_manager(&self, _path: &Path) {}
        fn open_url(&self, _url: &str) -> bool {
            true
        }
    }

    pub(crate) fn services() -> (Services, Fakes) {
        let extractor: Arc<dyn framecover_core::frames::FrameExtractor> =
            Arc::new(FakeExtractor(Box::new(|_, ms| {
                if ms == 666 {
                    Err(Error::Extraction {
                        path: "/fake/video.mp4".into(),
                        offset_ms: ms,
                        cause: "decode fail".into(),
                    })
                } else {
                    Ok(RgbImage::new(32, 32))
                }
            })));
        let writer = Arc::new(FakeWriter::default());
        let copier = Arc::new(FakeCopier::default());
        let invalidator = Arc::new(FakeInvalidator::default());
        let services = Services {
            loader: Arc::new(FakeLoader(Box::new(|p| {
                if p.extension().is_some_and(|e| e == "wmv") {
                    Err(Error::UnsupportedFormat(p.to_owned()))
                } else if p.exists() || p.starts_with("/fake") {
                    Ok(VideoFile {
                        path: p.to_owned(),
                        ..video(5000)
                    })
                } else {
                    Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "missing",
                    )))
                }
            }))),
            extractor: Arc::clone(&extractor),
            frame_sources: extractor_sources(extractor),
            writer: writer.clone(),
            copier: copier.clone(),
            converter: Arc::new(FakeConverter(Box::new(|_, d| Ok(d.to_owned())))),
            update_checker: None,
            invalidator: invalidator.clone(),
            desktop: Arc::new(NullDesktop),
        };
        (
            services,
            Fakes {
                writer,
                copier,
                invalidator,
            },
        )
    }

    fn job(destination: Option<&str>) -> SaveJob {
        SaveJob {
            video: Arc::new(video(5000)),
            thumbnail: Arc::new(RgbImage::new(8, 8)),
            position_ms: Some(1234),
            destination: destination.map(PathBuf::from),
            overwrite: false,
            as_mp4: false,
        }
    }

    fn mp4_job(destination: &Path, overwrite: bool) -> SaveJob {
        SaveJob {
            video: Arc::new(VideoFile {
                path: "/fake/clip.mkv".into(),
                ..video(5000)
            }),
            destination: Some(destination.to_owned()),
            overwrite,
            as_mp4: true,
            ..job(None)
        }
    }

    pub(crate) fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn save_as_mp4_works_in_the_temp_dir_and_leaves_only_the_copy() {
        let dir = tempfile::tempdir().unwrap();
        let output_dir = dir.path().to_owned();
        let (mut s, fakes) = services();
        let staged = Arc::new(std::sync::Mutex::new(PathBuf::new()));
        let seen = Arc::clone(&staged);
        s.converter = Arc::new(FakeConverter(Box::new(move |src, dst| {
            assert_eq!(src, Path::new("/fake/clip.mkv"));
            assert!(dst.starts_with(std::env::temp_dir()));
            assert!(!dst.starts_with(&output_dir));
            std::fs::write(dst, b"converted").unwrap();
            *seen.lock().unwrap() = dst.to_owned();
            Ok(dst.to_owned())
        })));
        let destination = dir.path().join("clip-thumbnail.mp4");
        let mut stages = Vec::new();
        let result = run_apply(&s, &mp4_job(&destination, false), &mut |stage, done| {
            stages.push((stage.to_owned(), done.is_some()))
        });
        assert!(result.success, "{:?}", result.error_message);
        assert_eq!(result.output_path.as_deref(), Some(destination.as_path()));
        assert_eq!(std::fs::read(&destination).unwrap(), b"converted");
        assert_eq!(names(dir.path()), ["clip-thumbnail.mp4"]);

        let staged = staged.lock().unwrap().clone();
        assert_eq!(
            *fakes.writer.writes.lock().unwrap(),
            vec![(staged.clone(), Some(1234))]
        );
        assert!(!staged.parent().unwrap().exists());
        assert!(fakes.copier.calls.lock().unwrap().is_empty());
        assert_eq!(stages[0], (CONVERT_STAGE.to_owned(), false));
        assert_eq!(stages[1], (CONVERT_STAGE.to_owned(), true));
        assert!(stages.contains(&(PUBLISH_STAGE.to_owned(), true)));
    }

    #[test]
    fn save_as_mp4_reports_existing_destination_before_converting() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("clip-thumbnail.mp4");
        std::fs::write(&destination, b"old").unwrap();
        let (mut s, fakes) = services();
        s.converter = Arc::new(FakeConverter(Box::new(|_, _| {
            panic!("must not convert when the destination exists")
        })));
        let result = run_apply(&s, &mp4_job(&destination, false), &mut |_, _| {});
        assert_eq!(result.error_code, Some(ApplyError::DestinationExists));
        assert!(fakes.copier.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn save_as_mp4_conversion_failure_is_reported_and_staging_removed() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("clip-thumbnail.mp4");
        let (mut s, fakes) = services();
        s.converter = Arc::new(FakeConverter(Box::new(|_, dst| {
            std::fs::write(dst, b"partial").unwrap();
            Err(Error::Conversion("encoder failed".into()))
        })));
        let result = run_apply(&s, &mp4_job(&destination, false), &mut |_, _| {});
        assert!(!result.success);
        assert_eq!(result.error_code, Some(ApplyError::FfmpegError));
        assert!(result.error_message.unwrap().contains("encoder failed"));
        assert!(fakes.copier.calls.lock().unwrap().is_empty());
        assert!(names(dir.path()).is_empty());
    }

    #[test]
    fn unsupported_format_requests_conversion() {
        let (s, _) = services();
        assert!(
            matches!(run_load(&s, Path::new("/fake/a.wmv")), LoadOutcome::Unsupported(p) if p == Path::new("/fake/a.wmv"))
        );
    }

    #[test]
    fn load_success_and_failure() {
        let (s, _) = services();
        assert!(matches!(
            run_load(&s, Path::new("/fake/a.mp4")),
            LoadOutcome::Loaded(_)
        ));
        match run_load(&s, Path::new("Z:/definitely/missing.mp4")) {
            LoadOutcome::Failed(details) => assert!(details.contains("missing")),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn extract_error_has_details() {
        let (s, _) = services();
        let mut source = (s.frame_sources)(&video(5000));
        assert!(run_frame_at(source.as_mut(), 10).is_ok());
        let err = run_frame_at(source.as_mut(), 666).unwrap_err();
        assert!(err.contains("decode fail"));
    }

    #[test]
    fn conversion_reports_output_and_progress() {
        let converter = FakeConverter(Box::new(|_, d| Ok(d.to_owned())));
        let mut progress = Vec::new();
        let out = run_convert(
            &converter,
            Path::new("a.wmv"),
            Path::new("a.mp4"),
            &mut |m| progress.push(m.to_owned()),
        );
        assert_eq!(out.unwrap(), PathBuf::from("a.mp4"));
        assert_eq!(progress, ["Remuxing to MP4"]);
        let failing = FakeConverter(Box::new(|_, _| Err(Error::Conversion("boom".into()))));
        assert!(
            run_convert(&failing, Path::new("a"), Path::new("b"), &mut |_| {})
                .unwrap_err()
                .contains("boom")
        );
    }

    #[test]
    fn apply_emits_save_and_cache_progress_and_invalidates() {
        let (s, f) = services();
        let mut stages = Vec::new();
        let result = run_apply(&s, &job(None), &mut |name, t| {
            stages.push((name.to_owned(), t.is_some()))
        });
        assert!(result.success);
        assert_eq!(
            stages,
            [
                ("Writing thumbnail".to_owned(), false),
                ("Writing thumbnail".to_owned(), true),
                (CACHE_STAGE.to_owned(), false),
                (CACHE_STAGE.to_owned(), true),
            ]
        );
        assert_eq!(
            f.writer.writes.lock().unwrap()[0],
            (PathBuf::from("/fake/video.mp4"), Some(1234))
        );
        assert_eq!(
            f.invalidator.calls.lock().unwrap()[0],
            (PathBuf::from("/fake/video.mp4"), true)
        );
    }

    #[test]
    fn apply_failure_skips_invalidator() {
        let (s, f) = services();
        *f.writer.result.lock().unwrap() = Some(ApplyResult::failure(ApplyError::FfmpegError, "x"));
        assert!(!run_apply(&s, &job(None), &mut |_, _| {}).success);
        assert!(f.invalidator.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn destination_saves_copy_and_invalidates_the_copy() {
        let (s, f) = services();
        let result = run_apply(&s, &job(Some("/fake/video-thumbnail.mp4")), &mut |_, _| {});
        assert!(result.success);
        assert!(f.writer.writes.lock().unwrap().is_empty());
        assert_eq!(
            f.copier.calls.lock().unwrap()[0],
            (
                PathBuf::from("/fake/video-thumbnail.mp4"),
                false,
                Some(1234)
            )
        );
        assert_eq!(
            f.invalidator.calls.lock().unwrap()[0].0,
            PathBuf::from("/fake/video-thumbnail.mp4")
        );
    }

    #[test]
    fn destination_collision_skips_cache() {
        let (s, f) = services();
        *f.copier.result.lock().unwrap() = Some(ApplyResult::failure(
            ApplyError::DestinationExists,
            "exists",
        ));
        let result = run_apply(&s, &job(Some("/fake/c.mp4")), &mut |_, _| {});
        assert_eq!(result.error_code, Some(ApplyError::DestinationExists));
        assert!(f.invalidator.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn update_check_messages() {
        let ok = FakeUpdateChecker(Box::new(|v| {
            Ok(UpdateInfo {
                status: UpdateStatus::UpToDate,
                current_version: v.to_owned(),
                latest_version: Some(v.to_owned()),
                release_url: String::new(),
            })
        }));
        assert_eq!(run_update_check(&ok, "1.0").unwrap().current_version, "1.0");
        let user = FakeUpdateChecker(Box::new(|_| Err(Error::UpdateCheck("offline".into()))));
        assert_eq!(run_update_check(&user, "1.0").unwrap_err(), "offline");
        let other = FakeUpdateChecker(Box::new(|_| Err(Error::Other("bug".into()))));
        assert_eq!(
            run_update_check(&other, "1.0").unwrap_err(),
            UNEXPECTED_UPDATE_FAILURE
        );
    }

    #[test]
    fn guarded_turns_panics_into_errors() {
        assert_eq!(guarded(|| 5).unwrap(), 5);
        let err = guarded(|| -> u32 { panic!("not yet implemented: loader") }).unwrap_err();
        assert!(err.contains("not yet implemented: loader"));
        assert!(!in_guarded_section());
    }
}

/// End-to-end checks of the GUI's job bodies against the real core
/// services and the vendored FFmpeg (no window involved).
#[cfg(test)]
mod production_tests {
    use super::*;
    use crate::controller::{default_copy_path, suggest_conversion_path};
    use std::sync::Arc;

    fn generate(path: &Path, extra: &[&str]) {
        let mut args = vec![
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=25:duration=3",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=3",
        ];
        args.extend_from_slice(extra);
        args.push(path.to_str().unwrap());
        framecover_core::ffmpeg::ffmpeg(&args).expect("generate fixture");
    }

    fn loaded(services: &Services, path: &Path) -> VideoFile {
        match run_load(services, path) {
            LoadOutcome::Loaded(video) => *video,
            other => panic!("expected a loaded video, got {other:?}"),
        }
    }

    #[test]
    fn open_scrub_save_copy_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("clip.mp4");
        generate(
            &source,
            &["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac"],
        );
        let services = Services::production();

        let video = loaded(&services, &source);
        assert_eq!((video.width, video.height), (320, 240));
        assert_eq!(services.writer.reencode_reason(&video), None);
        let mut frames = (services.frame_sources)(&video);
        let frame = run_frame_at(frames.as_mut(), 1200).unwrap();
        assert!(frame == services.extractor.extract(&video, 1200).unwrap());
        assert_eq!(frame.dimensions(), (320, 240));

        let destination = default_copy_path(&source);
        let job = SaveJob {
            video: Arc::new(video),
            thumbnail: Arc::new(frame),
            position_ms: Some(1200),
            destination: Some(destination.clone()),
            overwrite: false,
            as_mp4: false,
        };
        let mut stages = Vec::new();
        let result = run_apply(&services, &job, &mut |name, done| {
            if done.is_none() {
                stages.push(name.to_owned());
            }
        });
        assert!(result.success, "{:?}", result.error_message);
        assert!(stages.iter().any(|s| s == CACHE_STAGE), "{stages:?}");

        let copy = loaded(&services, result.output_path.as_deref().unwrap());
        assert!(copy.existing_thumbnail.is_some());
        assert_eq!(
            copy.thumbnail_position_ms,
            Some(1200 + result.duration_shift_ms)
        );
    }

    #[test]
    fn save_mkv_as_mp4_with_real_ffmpeg() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("clip.mkv");
        generate(
            &source,
            &["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac"],
        );
        let services = Services::production();
        let video = loaded(&services, &source);
        let mut frames = (services.frame_sources)(&video);
        let frame = run_frame_at(frames.as_mut(), 1200).unwrap();
        drop(frames);

        let destination = dir.path().join("clip-thumbnail.mp4");
        let job = SaveJob {
            video: Arc::new(video),
            thumbnail: Arc::new(frame),
            position_ms: Some(1200),
            destination: Some(destination.clone()),
            overwrite: false,
            as_mp4: true,
        };
        let result = run_apply(&services, &job, &mut |_, _| {});
        assert!(result.success, "{:?}", result.error_message);
        assert_eq!(result.output_path.as_deref(), Some(destination.as_path()));

        let copy = loaded(&services, &destination);
        assert_eq!(copy.format, framecover_core::VideoFormat::Mp4);
        assert!(copy.existing_thumbnail.is_some());
        // No staging files and no receipt; the source is kept.
        assert_eq!(
            super::tests::names(dir.path()),
            ["clip-thumbnail.mp4", "clip.mkv"]
        );
    }

    /// The app releases the preview's decoder before an in-place save, which
    /// replaces the file (impossible on Windows while ffmpeg holds it open).
    #[test]
    fn scrub_release_and_save_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("clip.mp4");
        generate(
            &source,
            &["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac"],
        );
        let services = Services::production();
        let video = loaded(&services, &source);
        let mut frames = (services.frame_sources)(&video);
        let frame = run_frame_at(frames.as_mut(), 1000).unwrap();
        run_frame_at(frames.as_mut(), 1040).unwrap();
        drop(frames);

        let job = SaveJob {
            video: Arc::new(video),
            thumbnail: Arc::new(frame),
            position_ms: Some(1000),
            destination: None,
            overwrite: false,
            as_mp4: false,
        };
        let result = run_apply(&services, &job, &mut |_, _| {});
        assert!(result.success, "{:?}", result.error_message);
        assert!(loaded(&services, &source).existing_thumbnail.is_some());
    }

    /// Frames of the playable (non-cover) video stream.
    fn video_frame_count(path: &Path) -> u64 {
        use framecover_core::ffmpeg::{Tool, command, run};
        let output = run(command(Tool::Ffprobe)
            .unwrap()
            .args([
                "-v",
                "error",
                "-count_packets",
                "-select_streams",
                "v",
                "-show_entries",
                "stream=nb_read_packets:stream_disposition=attached_pic",
                "-of",
                "json",
            ])
            .arg(path))
        .expect("ffprobe");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        json["streams"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["disposition"]["attached_pic"] == 0)
            .and_then(|s| s["nb_read_packets"].as_str()?.parse().ok())
            .expect("a playable video stream")
    }

    fn write_png(path: &Path, width: u32, height: u32, rgb: [u8; 3]) {
        let image = RgbImage::from_pixel(width, height, image::Rgb(rgb));
        std::fs::write(path, framecover_core::imaging::encode_png(&image).unwrap()).unwrap();
    }

    /// An image cover saved in place is marked as an inserted preview, so a
    /// second image (and then a frame) replaces it instead of stacking.
    #[test]
    fn image_covers_replace_each_other_in_place() {
        use framecover_core::mp4_tags::{
            PREVIEW_FROM_FRAME, PREVIEW_FROM_IMAGE, read_preview_source,
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("clip.mp4");
        generate(
            &source,
            &["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac"],
        );
        let (tall, wide) = (dir.path().join("tall.png"), dir.path().join("wide.png"));
        write_png(&tall, 100, 300, [255, 0, 0]);
        write_png(&wide, 600, 100, [0, 255, 0]);
        let services = Services::production();
        let frames_before = video_frame_count(&source);

        let save = |video: VideoFile, thumbnail: RgbImage, position_ms: Option<u64>| {
            let job = SaveJob {
                video: Arc::new(video),
                thumbnail: Arc::new(thumbnail),
                position_ms,
                destination: None,
                overwrite: false,
                as_mp4: false,
            };
            let result = run_apply(&services, &job, &mut |_, _| {});
            assert!(result.success, "{:?}", result.error_message);
            loaded(&services, &source)
        };

        let video = loaded(&services, &source);
        assert!(!video.has_inserted_preview());
        let (fit, _) = run_load_image(&tall, video.width, video.height).unwrap();
        assert_eq!(fit.dimensions(), (320, 240));
        let video = save(video, fit, None);
        assert!(video.existing_thumbnail.is_some());
        assert_eq!(
            (video.thumbnail_position_ms, video.thumbnail_frame_number),
            (None, None),
            "no position to restore"
        );
        assert!(video.has_inserted_preview());
        assert_eq!(
            read_preview_source(&source).as_deref(),
            Some(PREVIEW_FROM_IMAGE)
        );
        assert_eq!(video_frame_count(&source), frames_before + 1);

        let (_, crop) = run_load_image(&wide, video.width, video.height).unwrap();
        assert_eq!(crop.get_pixel(0, 0).0, [0, 255, 0], "cropped: no bars");
        let video = save(video, crop, None);
        assert!(video.has_inserted_preview());
        assert_eq!(video_frame_count(&source), frames_before + 1, "replaced");

        // Back to a frame: the position is recorded again.
        let frame = services.extractor.extract(&video, 1500).unwrap();
        let video = save(video, frame, Some(1500));
        assert_eq!(video.thumbnail_position_ms, Some(1500));
        assert_eq!(
            read_preview_source(&source).as_deref(),
            Some(PREVIEW_FROM_FRAME)
        );
        assert_eq!(video_frame_count(&source), frames_before + 1);
    }

    #[test]
    fn unreadable_image_reports_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.png");
        std::fs::write(&path, b"not a picture").unwrap();
        let err = run_load_image(&path, 320, 240).unwrap_err();
        assert!(err.contains("broken.png"), "{err}");
    }

    #[test]
    fn unsupported_container_converts_and_loads() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("clip.ts");
        generate(&source, &["-c:v", "mpeg2video", "-c:a", "mp2"]);
        let services = Services::production();
        assert!(matches!(
            run_load(&services, &source),
            LoadOutcome::Unsupported(_)
        ));
        let destination = suggest_conversion_path(&source, |p| p.exists());
        let out = run_convert(
            services.converter.as_ref(),
            &source,
            &destination,
            &mut |_| {},
        )
        .unwrap();
        let video = loaded(&services, &out);
        assert_eq!(services.writer.reencode_reason(&video), None);
    }
}
