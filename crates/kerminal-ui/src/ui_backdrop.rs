//! The background filter of the main element only serves to decorate the existing elements; the layout, hit count, focus, and lifecycle are still managed by the original elements.
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, App, Bounds, Corners, Element, ElementId, GlobalElementId, InspectorElementId,
    IntoElement, LayoutId, Pixels, Window, px,
};

use crate::theme::ThemeTokens;

struct BackdropFilterElement {
    content: AnyElement,
    radius: Pixels,
    corners: Corners<Pixels>,
    saturation: f32,
}

/// The Full Window mode filter is drawn before the original mask, thereby preventing the color of the mask from mixing into the background sampling or creating an additional interactive layer.
///
/// @author kongweiguang
pub(crate) fn modal_backdrop(content: impl IntoElement, theme: ThemeTokens) -> AnyElement {
    BackdropFilterElement {
        content: content.into_any_element(),
        radius: theme.modal_blur_radius,
        corners: Corners::all(px(0.)),
        saturation: 1.0,
    }
    .into_any_element()
}

/// The compact tool drawer uses a lightweight 2px mask filter. Please avoid using the 12px intensity of the dialog box for this purpose.
///
/// @author kongweiguang
pub(crate) fn compact_backdrop(content: impl IntoElement, theme: ThemeTokens) -> AnyElement {
    BackdropFilterElement {
        content: content.into_any_element(),
        radius: theme.tool_drawer_blur_radius,
        corners: Corners::all(px(0.)),
        saturation: 1.0,
    }
    .into_any_element()
}

/// The filter for floating surfaces uses the actual layout boundaries, and samples before the surface's own background, borders, and sub-content.
///
/// @author kongweiguang
pub(crate) fn floating_surface(
    content: impl IntoElement,
    theme: ThemeTokens,
    corner_radius: Pixels,
) -> AnyElement {
    BackdropFilterElement {
        content: content.into_any_element(),
        radius: theme.floating_blur_radius,
        corners: Corners::all(corner_radius),
        saturation: theme.floating_saturation,
    }
    .into_any_element()
}

/// The menu and other floating layers use the same lightweight material. The original PopupMenu retains its unique layout and interaction tree.
///
/// @author kongweiguang
pub(crate) fn context_menu_surface(content: impl IntoElement, theme: ThemeTokens) -> AnyElement {
    BackdropFilterElement {
        content: content.into_any_element(),
        radius: theme.floating_blur_radius,
        corners: Corners::all(theme.radius),
        saturation: theme.floating_saturation,
    }
    .into_any_element()
}

impl Element for BackdropFilterElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    /// Stateless decorators do not introduce any IDs, ensuring that the original control’s persistent identity and focus path remain stable.
    fn id(&self) -> Option<ElementId> {
        None
    }

    /// The debugging source is still provided by the actually decorated control elements, thereby avoiding the creation of fake interactive nodes.
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    /// Reuse the unique layout node for sub-elements to prevent the size of absolutely positioned or restricted forms from being changed by additional containers.
    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.content.request_layout(window, cx), ())
    }

    /// Hit rate, accessibility, and focus are still pre-painted based on the original tree structure. No mouse listeners are registered for the materials.
    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.content.prepaint(window, cx);
    }

    /// GPU sampling must occur before the decorated surface; platforms that do not support this feature will follow Windows' fallback behavior without any filters.
    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        window.paint_backdrop_filter(bounds, self.radius, self.corners, self.saturation);
        self.content.paint(window, cx);
    }
}
