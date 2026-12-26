//! Background work: all blocking ISO parsing, conversion and FTP upload happens
//! here so the GTK main loop never waits on a spinning disk or the network.

use std::path::{Path, PathBuf};
use std::fs;

use iso2god_next::{CancelToken, ConvertOptions, IsoInfo, TrimMode, icon};
use relm4::ComponentSender;

use crate::app::{AppModel, AppMsg};
use crate::ftp;
use crate::settings::FtpSettings;

/// One image queued for the current run, together with the metadata read when
/// it was added (the package folder name depends on it).
#[derive(Debug, Clone)]
pub struct Job {
    pub path: PathBuf,
    pub info: Option<IsoInfo>,
    pub archive: bool,
    pub icon: Option<Vec<u8>>,
}

/// Which of an entry's two icons a worker thread was preparing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconKind {
    /// Found for the game: its own, or else downloaded from Xbox Live.
    Game,
    /// A picture the user chose.
    Custom,
}

/// How a single ISO conversion ended.
#[derive(Debug)]
pub enum FileOutcome {
    Done { uploaded: bool },
    AlreadyConverted,
    Cancelled,
    Failed(String),
}

/// Reads metadata for every path, reporting each result as it arrives.
pub fn inspect(sender: ComponentSender<AppModel>, paths: Vec<PathBuf>) {
    std::thread::spawn(move || {
        for path in paths {
            let result = iso2god_next::inspect(&path)
                .map(Box::new)
                .map_err(|error| describe(&error));
            sender.input(AppMsg::Inspected(path, result));
        }
    });
}

/// Looks for the icon of a game: the one in the game itself, and if that cannot
/// be read and `download` is set, the one on Xbox Live. The result is `Ok(None)`
/// when there is none.
pub fn find_icon(sender: ComponentSender<AppModel>, path: PathBuf, title_id: u32, download: bool) {
    std::thread::spawn(move || {
        let result = icon::find(&path, title_id, download)
            .map(|found| found.map(|(png, _origin)| png))
            .map_err(|error| describe(&error));
        sender.input(AppMsg::IconLoaded(path, IconKind::Game, result));
    });
}

/// Turns a picture the user chose into a game icon.
pub fn load_icon(sender: ComponentSender<AppModel>, path: PathBuf, picture: PathBuf) {
    std::thread::spawn(move || {
        let result = icon::from_file(&picture)
            .map(Some)
            .map_err(|error| describe(&error));
        sender.input(AppMsg::IconLoaded(path, IconKind::Custom, result));
    });
}

/// Converts the given ISOs one at a time into `dest_dir`, then uploads each
/// finished package when FTP is enabled.
pub fn convert_all(
    sender: ComponentSender<AppModel>,
    jobs: Vec<Job>,
    dest_dir: PathBuf,
    cancel: CancelToken,
    num_threads: usize,
    ftp_settings: Option<FtpSettings>,
) {
    std::thread::spawn(move || {
        for job in jobs {
            if cancel.is_cancelled() {
                sender.input(AppMsg::FileDone(job.path, FileOutcome::Cancelled));
                continue;
            }

            // A ZIP is expanded into a fresh temporary directory for this job
            // only. The directory is dropped before the next queued game starts.
            let temp = if job.archive {
                match extract_game_archive(&job.path) {
                    Ok(temp) => Some(temp),
                    Err(error) => {
                        sender.input(AppMsg::FileDone(
                            job.path,
                            FileOutcome::Failed(format!("{error:#}")),
                        ));
                        continue;
                    }
                }
            } else {
                None
            };

            let source = match temp.as_ref() {
                Some(temp) => match locate_game_source(temp.path()) {
                    Ok(source) => source,
                    Err(error) => {
                        sender.input(AppMsg::FileDone(
                            job.path,
                            FileOutcome::Failed(format!("{error:#}")),
                        ));
                        continue;
                    }
                },
                None => job.path.clone(),
            };

            if cancel.is_cancelled() {
                sender.input(AppMsg::FileDone(job.path, FileOutcome::Cancelled));
                break;
            }

            let info = match job.info.clone() {
                Some(info) => info,
                None => match iso2god_next::inspect(&source) {
                    Ok(info) => info,
                    Err(error) => {
                        sender.input(AppMsg::FileDone(
                            job.path,
                            FileOutcome::Failed(format!("Could not read the game in the ZIP: {error:#}")),
                        ));
                        continue;
                    }
                },
            };

            // ZIP entries cannot be matched until their metadata is read.
            // If a complete package is already present, skip conversion entirely.
            if is_complete_god_package(&info, &dest_dir) {
                sender.input(AppMsg::FileDone(job.path, FileOutcome::AlreadyConverted));
                continue;
            }

            let icon = job.icon.clone().or_else(|| {
                iso2god_next::game_icon(&source).ok().flatten()
            });
            let options = ConvertOptions {
                source,
                dest_dir: dest_dir.clone(),
                game_title: None,
                icon,
                trim: TrimMode::FromEnd,
                num_threads,
            };

            let last_marker = std::sync::atomic::AtomicU64::new(u64::MAX);
            let progress_sender = sender.clone();
            let progress_path = job.path.clone();

            let result = iso2god_next::convert_cancellable(&options, &cancel, |progress| {
                let marker = (progress.overall_fraction() * 1000.0).round() as u64;
                if last_marker.swap(marker, std::sync::atomic::Ordering::Relaxed) != marker {
                    progress_sender.input(AppMsg::Progress(progress_path.clone(), progress));
                }
            });

            // Release extracted files as soon as conversion finishes; an FTP
            // upload reads the completed GOD package, not the extracted source.
            drop(temp);

            let mut outcome = match result {
                Ok(()) => {
                    let upload_job = Job {
                        path: job.path.clone(),
                        info: Some(info),
                        archive: job.archive,
                        icon: None,
                    };
                    upload_if_enabled(&sender, &upload_job, &dest_dir, &cancel, ftp_settings.as_ref())
                }
                Err(error) => {
                    if cancel.is_cancelled() || error.is::<iso2god_next::Cancelled>() {
                        FileOutcome::Cancelled
                    } else {
                        eprintln!("iso2god-next-gui: {}: {error:#}", job.path.display());
                        FileOutcome::Failed(describe(&error))
                    }
                }
            };

            // The original archive is removed only after conversion AND any
            // configured upload have succeeded. Failed/cancelled jobs preserve it.
            if matches!(&outcome, FileOutcome::Done { .. }) && job.archive {
                if let Err(error) = fs::remove_file(&job.path) {
                    outcome = FileOutcome::Failed(format!(
                        "Converted, but could not delete the source ZIP: {error}"
                    ));
                }
            }

            let cancelled = matches!(&outcome, FileOutcome::Cancelled);
            sender.input(AppMsg::FileDone(job.path, outcome));

            if cancelled {
                break;
            }
        }

        sender.input(AppMsg::AllDone);
    });
}


/// A package is complete only when its GOD data directory exists and contains
/// at least one regular data file. An empty/incomplete folder remains retryable.
fn is_complete_god_package(info: &IsoInfo, dest_dir: &Path) -> bool {
    let data_dir = info.package_dir_path(dest_dir).join("00007000");
    fs::read_dir(data_dir)
        .ok()
        .is_some_and(|mut entries| entries.any(|entry| {
            entry.ok().is_some_and(|entry| entry.file_type().ok().is_some_and(|kind| kind.is_file()))
        }))
}

/// Extract one ZIP safely, rejecting path traversal and symbolic links.
fn extract_game_archive(archive_path: &Path) -> anyhow::Result<tempfile::TempDir> {
    use anyhow::{bail, Context};
    use std::io;
    use zip::ZipArchive;

    const MAX_UNPACKED: u64 = 200 * 1024 * 1024 * 1024;
    let temp = tempfile::Builder::new()
        .prefix("iso2god-next-")
        .tempdir()
        .context("could not create a temporary extraction directory")?;
    let file = fs::File::open(archive_path)
        .with_context(|| format!("could not open ZIP {}", archive_path.display()))?;
    let mut zip = ZipArchive::new(file).context("not a valid ZIP archive")?;
    let mut total = 0u64;

    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).context("could not read ZIP entry")?;
        let raw_name = entry.name();
        let relative = Path::new(raw_name);
        if relative.as_os_str().is_empty()
            || relative.is_absolute()
            || relative.components().any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            bail!("ZIP contains an unsafe path; extraction was stopped");
        }
        let relative = relative.to_owned();
        if entry.unix_mode().is_some_and(|mode| mode & 0o170000 == 0o120000) {
            bail!("ZIP contains a symbolic link; extraction was stopped");
        }
        total = total.checked_add(entry.size()).context("ZIP size overflow")?;
        if total > MAX_UNPACKED {
            bail!("ZIP expands beyond the 200 GiB safety limit");
        }

        let output = temp.path().join(relative);
        if entry.is_dir() {
            fs::create_dir_all(&output)?;
            continue;
        }
        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut target = fs::File::create(&output)?;
        io::copy(&mut entry, &mut target)?;
    }
    Ok(temp)
}

/// Find exactly one game image or extracted XEX game folder, allowing a
/// single wrapper directory commonly added by ZIP tools.
fn locate_game_source(root: &Path) -> anyhow::Result<PathBuf> {
    use anyhow::bail;
    let mut isos = Vec::new();
    let mut xex_dirs = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries = fs::read_dir(&dir)?;
        let mut has_default_xex = false;
        for item in entries {
            let item = item?;
            let path = item.path();
            let kind = item.file_type()?;
            if kind.is_symlink() { continue; }
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file() {
                if path.extension().is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("iso")) {
                    isos.push(path.clone());
                }
                if item.file_name().to_string_lossy().eq_ignore_ascii_case("default.xex") {
                    has_default_xex = true;
                }
            }
        }
        if has_default_xex {
            xex_dirs.push(dir);
        }
    }
    let count = isos.len() + xex_dirs.len();
    if count == 0 {
        bail!("ZIP contains no Xbox ISO or folder with default.xex");
    }
    if count != 1 {
        bail!("ZIP contains more than one possible game; add one game per ZIP");
    }
    Ok(isos.into_iter().next().or_else(|| xex_dirs.into_iter().next()).unwrap())
}

/// Uploads a freshly converted package, returning the outcome of the whole
/// conversion-and-upload step.
fn upload_if_enabled(
    sender: &ComponentSender<AppModel>,
    job: &Job,
    dest_dir: &Path,
    cancel: &CancelToken,
    settings: Option<&FtpSettings>,
) -> FileOutcome {
    let Some(settings) = settings else {
        return FileOutcome::Done { uploaded: false };
    };

    if !settings.enabled || !settings.is_configured() {
        return FileOutcome::Done { uploaded: false };
    }
    if cancel.is_cancelled() {
        return FileOutcome::Cancelled;
    }

    let Some(info) = job.info.as_ref() else {
        return FileOutcome::Failed("Cannot upload: game metadata is unavailable".into());
    };

    sender.input(AppMsg::UploadStarted(job.path.clone()));
    let package_dir = info.package_dir_path(dest_dir);
    let relative = info.package_relative_path();

    let mut last_marker = u64::MAX;
    let mut last_sent = std::time::Instant::now();
    let mut last_notice: Option<String> = None;
    let progress_sender = sender.clone();
    let progress_path = job.path.clone();

    let result = ftp::upload_package(settings, &package_dir, &relative, cancel, |progress| {
        let marker =
            (progress.fraction() * 1000.0).round() as u64 + progress.files_done as u64 * 100_000;
        let stale = last_sent.elapsed() >= std::time::Duration::from_millis(500);
        let notice_changed = progress.notice != last_notice;
        if marker != last_marker || stale || notice_changed {
            last_marker = marker;
            last_notice.clone_from(&progress.notice);
            last_sent = std::time::Instant::now();
            progress_sender.input(AppMsg::UploadProgress(progress_path.clone(), progress));
        }
    });

    match result {
        Ok(()) => FileOutcome::Done { uploaded: true },
        Err(error) if cancel.is_cancelled() || error.is::<iso2god_next::Cancelled>() => {
            FileOutcome::Cancelled
        }
        Err(error) => {
            eprintln!(
                "iso2god-next-gui: upload {} -> {}: {error:#}",
                package_dir.display(),
                relative.display()
            );
            FileOutcome::Failed(format!("Converted, but the upload failed: {error:#}"))
        }
    }
}

/// One line, with the context chain but without the `anyhow` backtrace noise.
fn describe(error: &anyhow::Error) -> String {
    format!("{error:#}")
}
