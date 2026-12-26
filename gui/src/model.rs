//! The data the GUI keeps for every ISO image or game folder in the list.

use std::path::PathBuf;

use iso2god_next::{ConversionProgress, IsoInfo, SourceKind};

use crate::ftp::UploadProgress;

/// Where an entry is in the add -> convert -> upload workflow.
#[derive(Debug)]
pub enum EntryState {
    /// Metadata is being read on a worker thread.
    Inspecting,
    /// Nothing to do yet.
    Ready,
    /// Queued up for the current conversion run.
    Queued,
    Converting(ConversionProgress),
    Uploading(UploadProgress),
    /// A complete GOD package already exists in the selected output directory.
    AlreadyConverted,
    /// Converted, and optionally uploaded to the console.
    Done {
        uploaded: bool,
    },
    Cancelled,
    Failed(String),
}

#[derive(Debug)]
pub struct IsoEntry {
    pub path: PathBuf,
    pub info: Option<IsoInfo>,
    pub archive: bool,
    pub state: EntryState,
    /// The game's own icon, or failing that the one from Xbox Live.
    pub game_icon: Option<Vec<u8>>,
    /// A picture the user chose; it wins over the downloaded icon.
    pub custom_icon: Option<Vec<u8>>,
    /// Icons being downloaded or prepared on worker threads.
    pub icons_loading: u32,
    /// Bumped whenever the icon to show changes, so rows redraw only then.
    pub icon_revision: u32,
}

impl IsoEntry {
    pub fn new(path: PathBuf) -> Self {
        let archive = path.extension().is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("zip"));
        IsoEntry {
            path,
            info: None,
            archive,
            state: if archive { EntryState::Ready } else { EntryState::Inspecting },
            game_icon: None,
            custom_icon: None,
            icons_loading: 0,
            icon_revision: 0,
        }
    }

    /// The PNG to put in the package: the user's choice, else the game's.
    pub fn icon(&self) -> Option<&[u8]> {
        self.custom_icon.as_deref().or(self.game_icon.as_deref())
    }

    pub fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string())
    }

    /// Known game title, or the file stem (folder name) for games the title
    /// database doesn't know about.
    pub fn title(&self) -> String {
        match &self.info {
            Some(info) => info.display_name(&self.path),
            None if self.path.is_dir() => self.file_name(),
            None => self
                .path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_else(|| self.file_name()),
        }
    }

    pub fn is_folder(&self) -> bool {
        if self.archive { return false; }
        match &self.info {
            Some(info) => info.kind == SourceKind::Folder,
            None => self.path.is_dir(),
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self.state,
            EntryState::Done { .. } | EntryState::AlreadyConverted | EntryState::Cancelled | EntryState::Failed(_)
        )
    }
}
