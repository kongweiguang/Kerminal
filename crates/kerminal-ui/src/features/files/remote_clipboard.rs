//! It operates as a system clipboard function for file paths; file transfer continues to use the designated queue entry.
//!
//! @author kongweiguang

use kerminal_core::model::files::FileEndpoint;

use super::FilesPane;
use crate::locale;

impl FilesPane {
    /// The system’s clipboard only accepts lossless file paths. If the copy operation is successful, no interruption to the file browsing process occurs. Only when lossless copying is not possible will an error be reported.
    ///
    /// @author kongweiguang
    pub(super) fn copy_path_to_clipboard(
        &mut self,
        endpoint: &FileEndpoint,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        let path = match endpoint {
            FileEndpoint::Local { path } => path.to_str().map(str::to_owned),
            FileEndpoint::Remote { path, .. } | FileEndpoint::Container { path, .. } => {
                Some(path.as_str().to_owned())
            }
        };
        let Some(path) = path.filter(|path| !path.chars().any(char::is_control)) else {
            self.status = Some(
                locale::text(
                    "此路径无法无损复制到文本剪贴板。",
                    "This path cannot be copied losslessly to the text clipboard.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(path));
        // Success is recorded by the clipboard itself; no additional information or overrides are added to the status field. Failure, on the other hand, still results in visible feedback being retained.
    }
}
