//! It refers to the application port used for restoring the geometry and state of the original main window.
//!
//! @author kongweiguang

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::AppResult;

const MIN_WINDOW_WIDTH: u32 = 640;
const MIN_WINDOW_HEIGHT: u32 = 420;
const MAX_WINDOW_DIMENSION: u32 = 16_384;

/// The screen coordinates and dimensions of the main window in normal mode; this configuration is retained even when the window is maximized or in full screen mode.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WindowRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl WindowRect {
    /// Limit the size of persistent windows to prevent damage to configurations. Avoid creating windows with zero size or excessively large sizes.
    pub fn is_valid(self) -> bool {
        (MIN_WINDOW_WIDTH..=MAX_WINDOW_DIMENSION).contains(&self.width)
            && (MIN_WINDOW_HEIGHT..=MAX_WINDOW_DIMENSION).contains(&self.height)
    }
}

/// The state should be restored when the native window is reopened. The maximized and full-screen modes should retain the normal window dimensions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowStateSnapshot {
    pub normal_bounds: WindowRect,
    pub maximized: bool,
    pub fullscreen: bool,
    /// “None” indicates that the sidebar state has never been saved. The default expansion status is determined during the first load, based on the number of groups present.
    pub host_navigation: Option<HostNavigationWindowState>,
}

/// Only the stable group identities and the locations of ordinary views are saved. Searching for projections remains a temporary process.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HostNavigationWindowState {
    pub expanded_group_ids: Vec<String>,
    pub scroll_offset: i32,
}

/// In the normal operation mode, only the current file is accepted. The state of historical windows has been converted through one migration process before startup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowStateSource {
    Current,
}

/// It represents the explicit results of the state reading process. Damaged files, versions that are not yet available, as well as I/O errors, will not be treated as “empty” states and will not be written back.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WindowStateLoad {
    Missing,
    Restored {
        snapshot: WindowStateSnapshot,
        revision: Option<u64>,
        source: WindowStateSource,
    },
    Unavailable {
        reason: WindowStateUnavailableReason,
    },
}

/// The reason for the recovery from being unavailable is displayed in the window status message. It does not include absolute paths or configuration details.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WindowStateUnavailableReason {
    Corrupt,
    UnsupportedSchemaVersion(u32),
    StorageUnavailable,
    StorageLockUnavailable,
}

impl WindowStateUnavailableReason {
    /// Generate stable user prompts that do not reveal the local path or file contents.
    pub fn safe_message(&self) -> String {
        match self {
            Self::Corrupt => "窗口状态文件损坏，已保留原文件且本次不会写回。".to_owned(),
            Self::UnsupportedSchemaVersion(version) => {
                format!("窗口状态版本 {version} 暂不支持，原文件已保留且不会写回。")
            }
            Self::StorageUnavailable => "窗口状态存储不可用，本次将使用默认窗口布局。".to_owned(),
            Self::StorageLockUnavailable => {
                "窗口状态存储正由另一进程更新，本次不会覆盖其内容。".to_owned()
            }
        }
    }
}

/// It is necessary to clearly distinguish between the hidden behavior when the system tray is installed and the exit behavior when there is no tray.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClosePolicy {
    HideToTray,
    RequestQuit,
}

/// The window will only close and become hidden when the tray is successfully installed. Explicit exit will still be handled by the Root.
pub fn close_policy(tray_installed: bool) -> ClosePolicy {
    if tray_installed {
        ClosePolicy::HideToTray
    } else {
        ClosePolicy::RequestQuit
    }
}

/// It serves as the port for storing the state of native windows. The compare-and-swap mechanism ensures that the window geometry of another instance is not silently overwritten by those from the current instance.
#[async_trait]
pub trait WindowStateRepository: Send + Sync + 'static {
    /// Only the current format is read; any missing data is represented as “Missing”. No attempt is made to use sources from older versions anymore.
    ///
    /// @author kongweiguang
    async fn load(&self) -> AppResult<WindowStateLoad>;

    /// Write the data in the expected version; “None” indicates that the caller requires the current file to not exist yet.
    async fn compare_and_swap(
        &self,
        expected_revision: Option<u64>,
        snapshot: WindowStateSnapshot,
    ) -> AppResult<u64>;
}
