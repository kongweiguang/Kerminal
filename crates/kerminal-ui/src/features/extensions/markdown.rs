//! The README file in the expansion details is considered unreliable, and any embedded resources should not be loaded from this file.
//! @author kongweiguang

use gpui_kit::{
    AnyElement, IntoElement,
    base::{
        MarkdownExtensions, MarkdownNode, MarkdownParseContext, MarkdownPlugin, TextView,
        markdown_ast,
    },
};

struct StripUnsafe {
    block: bool,
}

impl MarkdownPlugin for StripUnsafe {
    /// Block-level elements and inline elements are intercepted separately, so that HTML or images do not fall back into the default resource loader.
    fn is_block(&self) -> bool {
        self.block
    }
    /// Specify the name of the plugin so that the Markdown parser can distinguish between different node processors.
    fn name(&self) -> &str {
        "kerminal-extension-readme-disabled-markup"
    }
    /// It is prohibited to use unreliable HTML or images. Additionally, all other Markdown formatting elements in the text should be retained.
    fn parse(
        &self,
        node: &markdown_ast::Node,
        _: &MarkdownParseContext<'_>,
    ) -> Option<MarkdownNode> {
        let blocked = match node {
            markdown_ast::Node::Html(_) => true,
            markdown_ast::Node::Image(_) | markdown_ast::Node::ImageReference(_) => !self.block,
            _ => false,
        };
        blocked.then(|| MarkdownNode::new(self.name(), ()).text(" "))
    }
}

/// README: The external links should be opened using the system browser. Additionally, the existing HTTPS URLs should be reused for verification purposes.
pub(super) fn render_readme(id: String, text: String) -> AnyElement {
    TextView::markdown(id, text)
        .markdown_extensions(
            MarkdownExtensions::default()
                .plugin(StripUnsafe { block: false })
                .plugin(StripUnsafe { block: true }),
        )
        .on_link_click(move |url, _, _, cx| {
            if let Some(url) = crate::plugins::external::view::allowed_external_url(url) {
                cx.open_url(url.as_str());
            }
        })
        .into_any_element()
}
