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
                match extract_game_archive(&job.path, &cancel) {
                    Ok(temp) => Some(temp),
                    Err(error) => {
                        let outcome = if cancel.is_cancelled() {
                            FileOutcome::Cancelled
                        } else {
                            FileOutcome::Failed(format!("ZIP extraction failed: {error:#}"))
                        };
                        sender.input(AppMsg::FileDone(job.path, outcome));
                        if cancel.is_cancelled() { break; }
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

            let info = match if job.archive { None } else { job.info.clone() } {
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

            if job.archive {
                sender.input(AppMsg::ArchiveInspected(job.path.clone(), Box::new(info.clone())));
            }

            // ZIP entries cannot be matched until their metadata is read.
            // If a complete package is already present, skip conversion entirely.
            if info.is_complete_god_package(&dest_dir) {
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
            if let Some(temp) = temp {
                if let Err(error) = temp.close() {
                    sender.input(AppMsg::FileDone(job.path, FileOutcome::Failed(format!(
                        "Could not clean the temporary extraction directory: {error}. Queue stopped; source ZIP retained."
                    ))));
                    break;
                }
            }

            let result = result.and_then(|()| info.check_god_package(&dest_dir));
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
            if matches!(&outcome, FileOutcome::Done { .. }) && job.archive && !cancel.is_cancelled() {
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


/// Prefer the same 7-Zip engine that can test these archives successfully.
/// Resolve an installed executable without launching a shell or trusting the
/// current working directory. Other platforms retain the built-in ZIP reader.
fn installed_7zip() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let dirs = ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"];
        for dir in dirs {
            if let Some(base) = std::env::var_os(dir) {
                let exe = PathBuf::from(base).join("7-Zip").join("7z.exe");
                if exe.is_absolute() && exe.is_file() { return Some(exe); }
            }
        }
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                let exe = dir.join("7z.exe");
                if exe.is_absolute() && exe.is_file() { return Some(exe); }
            }
        }
    }
    None
}

type ArchiveEntry = (PathBuf, bool, u64);

/// 7-Zip's technical listing may use either slash style. Normalize them before
/// validating names; no archive may write outside its private TEMP directory.
fn validate_archive_entries(entries: Vec<ArchiveEntry>) -> anyhow::Result<Vec<ArchiveEntry>> {
    use anyhow::{bail, Context};
    const MAX_UNPACKED: u64 = 200 * 1024 * 1024 * 1024;
    let mut total = 0u64;
    let mut seen = std::collections::HashSet::new();
    if entries.is_empty() { bail!("archive contains no files"); }
    for (relative, _, size) in &entries {
        let name = relative.to_string_lossy();
        if name.is_empty() || relative.is_absolute() || name.contains(':')
            || name.contains('\0') || name.contains('\\')
            || name.split('/').any(|part| part == "." || part == "..")
            || relative.components().any(|part| !matches!(part, std::path::Component::Normal(_))) {
            bail!("archive contains an unsafe path: {name}");
        }
        if relative.components().any(|part| {
            let value = part.as_os_str().to_string_lossy();
            let stem = value.split('.').next().unwrap_or("").to_ascii_uppercase();
            value.ends_with(' ') || value.ends_with('.') ||
                value.chars().any(|c| c.is_control() || matches!(c, '<' | '>' | '"' | '|' | '?' | '*')) ||
                matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9" | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9")
        }) {
            bail!("archive contains an unsafe Windows path: {name}");
        }
        if !seen.insert(name.trim_end_matches('/').to_lowercase()) {
            bail!("archive contains duplicate paths: {name}");
        }
        total = total.checked_add(*size).context("archive size overflow")?;
        if total > MAX_UNPACKED { bail!("archive expands beyond the 200 GiB safety limit"); }
    }
    Ok(entries)
}

/// Parse 7-Zip's bare technical listing, not the Rust ZIP central directory.
/// This also handles archives whose actual format differs from their extension.
fn parse_7zip_listing(listing: &str) -> anyhow::Result<Vec<ArchiveEntry>> {
    use anyhow::{bail, Context};
    let mut entries = Vec::new();
    let mut fields = std::collections::HashMap::<&str, &str>::new();
    let mut finish = |fields: &mut std::collections::HashMap<&str, &str>| -> anyhow::Result<()> {
        if fields.is_empty() { return Ok(()); }
        let path = fields.get("Path").context("7-Zip listing entry has no path")?;
        let attrs = fields.get("Attributes").copied().unwrap_or("");
        let directory = fields.get("Folder") == Some(&"+")
            || attrs.starts_with('D')
            || attrs.split_whitespace().any(|attr| attr.len() == 10 && attr.starts_with('d'))
            || path.ends_with('/') || path.ends_with('\\');
        let special_mode = attrs.split_whitespace().any(|attr| {
            attr.len() == 10 && matches!(attr.chars().next(), Some('l' | 'p' | 's' | 'b' | 'c'))
        });
        if special_mode || ["Symbolic Link", "Hard Link", "Alternate Stream"].iter()
            .any(|key| fields.get(key).is_some_and(|value| !value.is_empty() && *value != "-")) {
            bail!("archive contains a link or special file: {path}");
        }
        if fields.get("Encrypted") == Some(&"+") { bail!("archive is password protected"); }
        let size = match fields.get("Size").copied().filter(|v| !v.is_empty()) {
            Some(value) => value.parse::<u64>().context("invalid 7-Zip entry size")?,
            None if directory => 0,
            None => bail!("7-Zip listing entry has no size: {path}"),
        };
        entries.push((PathBuf::from(path.replace('\\', "/")), directory, size));
        fields.clear();
        Ok(())
    };
    for line in listing.trim_start_matches('\u{feff}').lines() {
        if line.trim().is_empty() {
            finish(&mut fields)?;
        } else {
            let (key, value) = line.split_once(" = ").context("unexpected 7-Zip listing format")?;
            // A duplicate key in a record can indicate a malformed/ambiguous name.
            if fields.insert(key, value).is_some() { bail!("ambiguous 7-Zip listing"); }
        }
    }
    finish(&mut fields)?;
    validate_archive_entries(entries)
}

fn list_with_7zip(exe: &Path, archive: &Path, cancel: &CancelToken) -> anyhow::Result<Vec<ArchiveEntry>> {
    use anyhow::{bail, Context};
    use std::io::{Read, Seek, SeekFrom};
    use std::process::{Command, Stdio};
    let mut listing = tempfile::tempfile().context("could not create 7-Zip listing file")?;
    let mut errors = tempfile::tempfile().context("could not create 7-Zip error log")?;
    let mut command = Command::new(exe);
    command.args(["l", "-slt", "-ba", "-sccUTF-8", "-spd", "--"]).arg(archive)
        .stdin(Stdio::null()).stdout(Stdio::from(listing.try_clone()?))
        .stderr(Stdio::from(errors.try_clone()?));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut child = command.spawn().context("could not launch installed 7-Zip for archive inspection")?;
    let status = loop {
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            bail!(iso2god_next::Cancelled);
        }
        if let Some(status) = child.try_wait()? { break status; }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    if !status.success() {
        errors.seek(SeekFrom::Start(0))?;
        let mut message = Vec::new();
        errors.take(16 * 1024).read_to_end(&mut message)?;
        bail!("7-Zip could not open the archive ({status}): {}", String::from_utf8_lossy(&message).trim());
    }
    if listing.metadata()?.len() > 128 * 1024 * 1024 { bail!("7-Zip listing is too large"); }
    listing.seek(SeekFrom::Start(0))?;
    let mut output = String::new();
    listing.read_to_string(&mut output).context("7-Zip listing is not valid UTF-8")?;
    parse_7zip_listing(&output)
}

/// Extract only once. If 7-Zip is available, it handles *both* listing and
/// extraction, including archives the Rust ZIP parser cannot open.
fn extract_game_archive(archive_path: &Path, cancel: &CancelToken) -> anyhow::Result<tempfile::TempDir> {
    use anyhow::{bail, Context};
    use std::io::{Read, Write};
    use zip::ZipArchive;

    let temp = tempfile::Builder::new()
        .prefix("iso2god-next-")
        .tempdir()
        .context("could not create a temporary extraction directory")?;

    let files = if let Some(exe) = installed_7zip() {
        let files = list_with_7zip(&exe, archive_path, cancel)?;
        extract_with_7zip(&exe, archive_path, temp.path(), cancel)?;
        files
    } else {
        let file = fs::File::open(archive_path)
            .with_context(|| format!("could not open ZIP {}", archive_path.display()))?;
        let mut zip = ZipArchive::new(file)
            .context("7-Zip was not found and the built-in ZIP reader could not open this archive; install 7-Zip")?;
        let mut entries = Vec::new();
        for index in 0..zip.len() {
            if cancel.is_cancelled() { bail!(iso2god_next::Cancelled); }
            let entry = zip.by_index_raw(index).context("could not read ZIP directory entry")?;
            if entry.unix_mode().is_some_and(|mode| !matches!(mode & 0o170000, 0 | 0o100000 | 0o040000)) {
                bail!("ZIP contains a symbolic link or special file: {}", entry.name());
            }
            entries.push((PathBuf::from(entry.name().replace('\\', "/")), entry.is_dir(), entry.size()));
        }
        let files = validate_archive_entries(entries)?;
        let mut buffer = vec![0u8; 1024 * 1024];
        for (index, (relative, directory, size)) in files.iter().enumerate() {
            if cancel.is_cancelled() { bail!(iso2god_next::Cancelled); }
            let mut entry = zip.by_index(index).with_context(|| format!(
                "could not decode ZIP entry {}; install 7-Zip for additional compression methods",
                relative.display()
            ))?;
            let output = temp.path().join(relative);
            if *directory {
                fs::create_dir_all(&output)?;
                continue;
            }
            if let Some(parent) = output.parent() { fs::create_dir_all(parent)?; }
            let mut target = fs::File::create(&output)?;
            let mut copied = 0u64;
            loop {
                if cancel.is_cancelled() { bail!(iso2god_next::Cancelled); }
                let count = entry.read(&mut buffer).with_context(|| format!(
                    "built-in ZIP decompression failed on {}; install 7-Zip to use its extraction engine",
                    relative.display()
                ))?;
                if count == 0 { break; }
                copied += count as u64;
                if copied > *size { bail!("ZIP entry exceeds its declared size"); }
                target.write_all(&buffer[..count]).context("writing extracted file (check free TEMP space)")?;
            }
        }
        files
    };
    for (relative, directory, size) in &files {
        let path = temp.path().join(relative);
        let actual = fs::symlink_metadata(&path)
            .with_context(|| format!("archive extraction did not produce {}", relative.display()))?;
        if (*directory && !actual.is_dir()) || (!*directory && (!actual.is_file() || actual.len() != *size)) {
            bail!("extracted entry does not match archive listing: {}", relative.display());
        }
    }
    Ok(temp)
}

#[cfg(test)]
mod archive_extraction_tests {
    use super::*;

    #[test]
    fn technical_listing_accepts_regular_files_and_rejects_traversal() {
        let result = parse_7zip_listing("Path = game.iso\nSize = 123\nAttributes = A\n\n").unwrap();
        assert_eq!(result, vec![(PathBuf::from("game.iso"), false, 123)]);
        assert!(parse_7zip_listing("Path = ../game.iso\nSize = 123\n\n").is_err());
        assert!(parse_7zip_listing("Path = link.iso\nSize = 123\nAttributes = A lrwxrwxrwx\n\n").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn archive_without_zip_central_directory_uses_7zip() {
        let exe = installed_7zip().expect("Windows CI needs installed 7-Zip");
        let source = tempfile::tempdir().unwrap();
        fs::write(source.path().join("game.iso"), b"test iso data").unwrap();
        let archive = source.path().join("test.zip");
        let result = std::process::Command::new(exe)
            .current_dir(source.path())
            .args(["a", "-t7z", "-y", "test.zip", "game.iso"])
            .output().unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        let extracted = extract_game_archive(&archive, &CancelToken::new()).unwrap();
        assert_eq!(fs::read(extracted.path().join("game.iso")).unwrap(), b"test iso data");
    }
}

fn extract_with_7zip(exe: &Path, archive: &Path, output: &Path, cancel: &CancelToken) -> anyhow::Result<()> {
    use anyhow::{bail, Context};
    use std::io::{Read, Seek, SeekFrom};
    use std::process::{Command, Stdio};

    let mut log = tempfile::tempfile().context("cannot create 7-Zip error log")?;
    let mut output_arg = std::ffi::OsString::from("-o");
    output_arg.push(output);
    let mut command = Command::new(exe);
    command.args(["x", "-y", "-bso0", "-bsp0", "-bse2", "-spd"])
        .arg(output_arg)
        .arg("--").arg(archive)
        .stdin(Stdio::null()).stdout(Stdio::null())
        .stderr(Stdio::from(log.try_clone()?));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let mut child = command.spawn().context("could not launch installed 7-Zip")?;
    let status = loop {
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            bail!(iso2god_next::Cancelled);
        }
        if let Some(status) = child.try_wait()? { break status; }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    if !status.success() {
        log.seek(SeekFrom::Start(0))?;
        let mut error = Vec::new();
        log.take(16 * 1024).read_to_end(&mut error)?;
        bail!("7-Zip extraction returned {status}: {}", String::from_utf8_lossy(&error).trim());
    }
    Ok(())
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
                if item.file_name().to_string_lossy().eq_ignore_ascii_case("default.xex") || item.file_name().to_string_lossy().eq_ignore_ascii_case("default.xbe") {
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
        bail!("ZIP contains no Xbox ISO or folder with default.xex/default.xbe");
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
