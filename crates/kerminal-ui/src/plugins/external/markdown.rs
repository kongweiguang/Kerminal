//! Plugin Markdown only allows text and legal HTTPS links; HTML and image loading are disabled.
//!
//! @author kongweiguang

use super::view::allowed_external_url;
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
    /// Block-level HTML and inline HTML / images are intercepted separately, preventing the parser from falling back to default resource loading paths.
    fn is_block(&self) -> bool {
        self.block
    }
    /// Both interceptors share side-effect-free text nodes and never register network or file resources.
    fn name(&self) -> &str {
        "kerminal-plugin-disabled-markup"
    }
    /// Only disallowed nodes are replaced; all other syntax is still handled by the Kit native Markdown parser.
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

/// Links uniformly go through HTTPS input validation instead of permission-set gating; the interceptor only preserves content rendering safety,
/// preventing HTML and images from being parsed into host resources. This is not a capability gate.
pub(super) fn render_markdown(id: String, text: String) -> AnyElement {
    let extensions = MarkdownExtensions::default()
        .plugin(StripUnsafe { block: false })
        .plugin(StripUnsafe { block: true });
    TextView::markdown(id, text)
        .markdown_extensions(extensions)
        .on_link_click(move |url, _, _, cx| {
            if let Some(url) = allowed_external_url(url) {
                cx.open_url(url.as_str());
            }
        })
        .into_any_element()
}
