use std::{cell::Cell, rc::Rc, time::Duration};

use gpui::{
    AnyElement, AnyTooltip, AnyView, App, AppContext as _, Bounds, Context, Div, Element,
    ElementId, EmptyView, Global, GlobalElementId, InspectorElementId, InteractiveElement,
    IntoElement, LayoutId, ParentElement, Pixels, Render, RenderOnce, Role, Stateful,
    StatefulInteractiveElement, Styled, Task, Window, canvas, deferred, div,
    prelude::FluentBuilder as _, px,
};

use crate::{Placement, Positioner, beyond_window::ExtendBeyondWindow as _};

const TOOLTIP_PRIORITY: usize = crate::TOP_PRIORITY + 1;
const WINDOW_MARGIN: Pixels = px(4.);

type TooltipBuilder = Rc<dyn Fn(&mut Window, &mut App) -> AnyView>;
type TooltipRenderer = Rc<dyn Fn(AnyView, TooltipTransition, &mut Window, &mut App) -> AnyElement>;

/// An unstyled tooltip popup.
///
/// This corresponds to Base UI's `Tooltip.Popup`: it owns the accessible
/// tooltip role and accepts application-owned content and presentation.
#[derive(IntoElement)]
pub struct Tooltip {
    base: Stateful<Div>,
}

impl Tooltip {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            base: div().id(id).role(Role::Tooltip),
        }
    }
}

impl Styled for Tooltip {
    fn style(&mut self) -> &mut gpui::StyleRefinement {
        self.base.style()
    }
}

impl ParentElement for Tooltip {
    fn extend(&mut self, children: impl IntoIterator<Item = AnyElement>) {
        self.base.extend(children);
    }
}

impl RenderOnce for Tooltip {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.base
    }
}

/// Application-wide timing for tooltips shown through [`TooltipOverlay`].
///
/// Read on every show and hide request, so installing new defaults takes
/// effect in windows that are already open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooltipDefaults {
    show_delay: Duration,
    grace_period: Duration,
    move_transition: bool,
}

impl Global for TooltipDefaults {}

impl TooltipDefaults {
    /// Creates the Base defaults: a 500 ms show delay, a 300 ms grace period
    /// and the move transition on.
    pub fn new() -> Self {
        Self {
            show_delay: Duration::from_millis(500),
            grace_period: Duration::from_millis(300),
            move_transition: true,
        }
    }

    /// Sets how long the pointer must rest on a trigger before its tooltip shows.
    pub fn with_show_delay(mut self, delay: Duration) -> Self {
        self.show_delay = delay;
        self
    }

    /// Sets how long a tooltip stays after the pointer leaves its trigger.
    ///
    /// Entering another trigger within this period switches to its tooltip
    /// without waiting for the show delay.
    pub fn with_grace_period(mut self, period: Duration) -> Self {
        self.grace_period = period;
        self
    }

    /// Sets whether a tooltip that takes over from another one moves and
    /// resizes from it, or shows in its own place at once.
    ///
    /// A tooltip that shows on its own still plays its enter animation.
    pub fn with_move_transition(mut self, enabled: bool) -> Self {
        self.move_transition = enabled;
        self
    }

    /// How long the pointer must rest on a trigger before its tooltip shows.
    pub fn show_delay(&self) -> Duration {
        self.show_delay
    }

    /// How long a tooltip stays after the pointer leaves its trigger.
    pub fn grace_period(&self) -> Duration {
        self.grace_period
    }

    /// Whether a tooltip that takes over from another one moves from it.
    pub fn move_transition(&self) -> bool {
        self.move_transition
    }

    /// Installs these defaults for the whole application.
    pub fn install(self, cx: &mut App) {
        cx.set_global(self);
    }

    /// Returns the installed defaults, or the Base ones when none were.
    pub fn global(cx: &App) -> Self {
        cx.try_global::<Self>().copied().unwrap_or_default()
    }
}

impl Default for TooltipDefaults {
    fn default() -> Self {
        Self::new()
    }
}

/// Content requested by a tooltip trigger.
#[derive(Clone)]
pub struct TooltipRequest {
    build: TooltipBuilder,
    trigger_bounds: Bounds<Pixels>,
    preferred_placement: Option<Placement>,
    offset: Pixels,
    show_delay: Option<Duration>,
    source: Option<TooltipSourceBinding>,
}

/// Binds a managed tooltip request to one element lifetime; invalidation never resets on remount.
///
/// @author kongweiguang
#[derive(Clone)]
struct TooltipSourceBinding {
    element_id: GlobalElementId,
    invalidated: Rc<Cell<bool>>,
}

impl TooltipRequest {
    pub fn new(
        trigger_bounds: Bounds<Pixels>,
        build: impl Fn(&mut Window, &mut App) -> AnyView + 'static,
    ) -> Self {
        Self {
            build: Rc::new(build),
            trigger_bounds,
            preferred_placement: None,
            offset: px(0.),
            show_delay: None,
            source: None,
        }
    }

    /// Prefers a side for the tooltip, falling back when it does not fit.
    pub fn with_placement(mut self, placement: Placement) -> Self {
        self.preferred_placement = Some(placement);
        self
    }

    #[deprecated(note = "use `with_placement`")]
    pub fn placement(self, placement: Placement) -> Self {
        self.with_placement(placement)
    }

    /// Sets the gap between the trigger and tooltip. Defaults to zero.
    pub fn with_offset(mut self, offset: Pixels) -> Self {
        self.offset = offset;
        self
    }

    /// Overrides [`TooltipDefaults::show_delay`] for this trigger.
    pub fn with_show_delay(mut self, delay: Duration) -> Self {
        self.show_delay = Some(delay);
        self
    }
}

/// Delays tooltip child prepaint until its original managed trigger survives this frame.
///
/// Note: `gpui-pre 0.3.14` provides a blanket `IntoElement` impl for all `Element` types.
///
/// @author kongweiguang
struct TooltipSourceGuard {
    child: AnyElement,
    source: TooltipSourceBinding,
}

impl TooltipSourceGuard {
    /// 将来源校验留在 deferred 子树外层，同时保持原内容的布局与事件归属。
    ///
    /// @author kongweiguang
    fn new(child: AnyElement, source: TooltipSourceBinding) -> Self {
        Self { child, source }
    }
}

impl Element for TooltipSourceGuard {
    type RequestLayoutState = ();
    type PrepaintState = bool;

    /// 不为生命周期包装器创建身份，避免改变内部定位元素的状态归属。
    ///
    /// @author kongweiguang
    fn id(&self) -> Option<ElementId> {
        None
    }

    /// 不把定位器的可访问性来源错误归到内部生命周期包装器。
    ///
    /// @author kongweiguang
    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    /// 完全委托原内容布局，避免生命周期检查改变弹层尺寸或位置。
    ///
    /// @author kongweiguang
    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (self.child.request_layout(window, cx), ())
    }

    /// 在子元素注册命中区之前拒绝已卸载或被遮挡的来源，避免失效弹层参与交互。
    ///
    /// @author kongweiguang
    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        if !window.managed_tooltip_source_is_live(&self.source.element_id) {
            self.source.invalidated.set(true);
            window.refresh();
            return false;
        }

        self.child.prepaint(window, cx);
        true
    }

    /// 只绘制通过当前帧来源校验的内容，失效时不向场景写入弹层图元。
    ///
    /// @author kongweiguang
    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if *prepaint {
            self.child.paint(window, cx);
        }
    }
}

/// Presentation transition requested by the Base tooltip lifecycle.
#[derive(Clone, Copy, Debug)]
pub enum TooltipTransition {
    Enter {
        epoch: usize,
    },
    Switch {
        epoch: usize,
        previous: Bounds<Pixels>,
        current: Bounds<Pixels>,
    },
}

/// Per-window tooltip provider and overlay.
///
/// Show requests are ignored on iOS and Android, where touch input must not
/// open hover tooltips. This does not control GPUI's native `.tooltip()` API.
pub struct TooltipOverlay {
    enabled: bool,
    content: Option<TooltipRequest>,
    previous_bounds: Option<Bounds<Pixels>>,
    epoch: usize,
    had_recent_tooltip: bool,
    animation_epoch: usize,
    is_switching: bool,
    show_task: Option<Task<()>>,
    hide_task: Option<Task<()>>,
    renderer: TooltipRenderer,
    /// An empty GPUI tooltip that holds the window's one tooltip place while
    /// this overlay shows one, so a native `.tooltip()` around the trigger
    /// does not show as well.
    native_placeholder: Option<AnyView>,
}

impl TooltipOverlay {
    pub fn new() -> Self {
        Self {
            enabled: !crate::is_mobile(),
            content: None,
            previous_bounds: None,
            epoch: 0,
            had_recent_tooltip: false,
            animation_epoch: 0,
            is_switching: false,
            show_task: None,
            hide_task: None,
            renderer: Rc::new(|view, _, _, _| div().child(view).into_any_element()),
            native_placeholder: None,
        }
    }

    pub fn render_with(
        mut self,
        renderer: impl Fn(AnyView, TooltipTransition, &mut Window, &mut App) -> AnyElement + 'static,
    ) -> Self {
        self.renderer = Rc::new(renderer);
        self
    }

    fn next_epoch(&mut self) -> usize {
        self.epoch += 1;
        self.epoch
    }

    /// 将 managed hover 的来源身份绑定到本次请求，避免同一 ID 重挂复用旧生命周期。
    ///
    /// 无来源的显式调用保持既有行为；延迟显示和 grace 切换都携带同一个不可复活 token。
    /// @author kongweiguang
    pub fn request_show(
        &mut self,
        mut content: TooltipRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Gate both delayed display and the immediate grace-period switch.
        // Keep this in Base so every managed component shares the policy.
        if !self.enabled {
            return;
        }
        if content.source.is_none() {
            content.source =
                window
                    .managed_tooltip_trigger()
                    .map(|element_id| TooltipSourceBinding {
                        element_id,
                        invalidated: Rc::new(Cell::new(false)),
                    });
        }
        self.hide_task = None;
        let show_delay = content
            .show_delay
            .unwrap_or_else(|| TooltipDefaults::global(cx).show_delay);
        let was_visible = self.content.is_some();
        if was_visible || self.had_recent_tooltip || show_delay.is_zero() {
            self.previous_bounds = self.content.as_ref().map(|content| content.trigger_bounds);
            self.content = Some(content);
            self.show_task = None;
            self.is_switching = was_visible;
            self.animation_epoch += 1;
            cx.notify();
            return;
        }

        let epoch = self.next_epoch();
        self.show_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(show_delay).await;
            let _ = this.update_in(cx, |this, _, cx| {
                if this.epoch == epoch {
                    this.content = Some(content);
                    this.previous_bounds = None;
                    this.is_switching = false;
                    this.animation_epoch += 1;
                    cx.notify();
                }
            });
        }));
    }

    pub fn request_hide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_task = None;
        if self.content.is_none() {
            return;
        }
        let epoch = self.next_epoch();
        let grace_period = TooltipDefaults::global(cx).grace_period;
        self.had_recent_tooltip = true;
        self.hide_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(grace_period).await;
            let _ = this.update_in(cx, |this, _, cx| {
                if this.epoch == epoch {
                    this.content = None;
                    this.previous_bounds = None;
                    this.had_recent_tooltip = false;
                    cx.notify();
                }
            });
        }));
    }

    pub fn hide(&mut self, cx: &mut Context<Self>) {
        let changed = self.content.is_some()
            || self.previous_bounds.is_some()
            || self.had_recent_tooltip
            || self.show_task.is_some()
            || self.hide_task.is_some();
        self.content = None;
        self.previous_bounds = None;
        self.had_recent_tooltip = false;
        self.is_switching = false;
        self.show_task = None;
        self.hide_task = None;
        if changed {
            cx.notify();
        }
    }
}

impl Default for TooltipOverlay {
    fn default() -> Self {
        Self::new()
    }
}

impl Render for TooltipOverlay {
    /// 在渲染新内容前丢弃已由 deferred prepaint 判定失效的来源请求。
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.content.as_ref().is_some_and(|content| {
            content
                .source
                .as_ref()
                .is_some_and(|source| source.invalidated.get())
        }) {
            self.hide(cx);
        }
        let Some(content) = self.content.as_ref() else {
            return div().into_any_element();
        };
        let view = (content.build)(window, cx);
        let transition = match (self.is_switching, self.previous_bounds) {
            (true, Some(previous)) => TooltipTransition::Switch {
                epoch: self.animation_epoch,
                previous,
                current: content.trigger_bounds,
            },
            _ => TooltipTransition::Enter {
                epoch: self.animation_epoch,
            },
        };
        let rendered = (self.renderer)(view, transition, window, cx);
        let placeholder = self
            .native_placeholder
            .get_or_insert_with(|| cx.new(|_| EmptyView).into())
            .clone();
        let layer = div()
            .child(
                TooltipPositioner::new(content.trigger_bounds)
                    .offset(content.offset)
                    .when_some(content.preferred_placement, |this, placement| {
                        this.placement(placement)
                    })
                    .child(rendered),
            )
            // GPUI draws only the last tooltip requested in a frame, and
            // this layer is prepainted after the content and its popups.
            .child(canvas(
                move |_, window, _| {
                    window.set_tooltip(AnyTooltip {
                        view: placeholder,
                        mouse_position: window.mouse_position(),
                        check_visible_and_update: Rc::new(|_, _, _| true),
                    });
                },
                |_, _, _, _| {},
            ))
            .into_any_element();
        let positioned = match content.source.as_ref() {
            Some(source) => TooltipSourceGuard::new(layer, source.clone()).into_any_element(),
            None => layer,
        };
        deferred(positioned)
            .with_priority(TOOLTIP_PRIORITY)
            .extend_beyond_window(cx)
            .into_any_element()
    }
}

/// An unstyled tooltip positioner with viewport-aware flipping and clamping.
///
/// This is a tooltip-named view of [`crate::Positioner`]'s side placement. It
/// adds no element of its own; the shared positioner is what gets rendered.
pub struct TooltipPositioner(Positioner);

impl TooltipPositioner {
    pub fn new(trigger_bounds: Bounds<Pixels>) -> Self {
        Self(Positioner::side(trigger_bounds).margin(WINDOW_MARGIN))
    }

    pub fn placement(mut self, placement: Placement) -> Self {
        self.0 = self.0.placement(placement);
        self
    }

    /// Sets the gap between the trigger and tooltip. Defaults to zero.
    pub fn offset(mut self, offset: Pixels) -> Self {
        self.0 = self.0.offset(offset);
        self
    }
}

impl ParentElement for TooltipPositioner {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.0.extend(elements);
    }
}

impl IntoElement for TooltipPositioner {
    type Element = Positioner;

    fn into_element(self) -> Self::Element {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, size};

    fn bounds(x: f32, y: f32, width: f32, height: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(x), px(y)), size(px(width), px(height)))
    }

    #[gpui::test]
    fn request_offset_reaches_popup_layout_and_preserves_edge_placement(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::Cell;

        struct Content(Rc<Cell<Option<Bounds<Pixels>>>>);
        impl Render for Content {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let measured = self.0.clone();
                gpui::canvas(
                    move |bounds, _, _| measured.set(Some(bounds)),
                    |_, _, _, _| {},
                )
                .w(px(40.))
                .h(px(24.))
            }
        }

        struct Harness(gpui::Entity<TooltipOverlay>);
        impl Render for Harness {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.0.clone())
            }
        }

        let measured = Rc::new(Cell::new(None));
        let (harness, cx) = cx.add_window_view(|_, cx| Harness(cx.new(|_| TooltipOverlay::new())));
        let overlay = cx.update(|_, cx| harness.read(cx).0.clone());
        cx.simulate_resize(size(px(500.), px(400.)));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let height = cx.update(|window, _| f32::from(window.viewport_size().height));
        for (trigger, placement, offset, expected) in [
            (
                bounds(100., 100., 40., 20.),
                Placement::Top,
                None,
                point(px(100.), px(76.)),
            ),
            (
                bounds(100., 100., 40., 20.),
                Placement::Top,
                Some(px(4.)),
                point(px(100.), px(72.)),
            ),
            (
                bounds(100., 100., 40., 20.),
                Placement::Bottom,
                Some(px(8.)),
                point(px(100.), px(128.)),
            ),
            (
                bounds(100., 100., 40., 20.),
                Placement::Left,
                Some(px(4.)),
                point(px(56.), px(98.)),
            ),
            (
                bounds(100., 100., 40., 20.),
                Placement::Right,
                Some(px(8.)),
                point(px(148.), px(98.)),
            ),
            (
                bounds(100., 4., 40., 20.),
                Placement::Top,
                Some(px(4.)),
                point(px(100.), px(28.)),
            ),
            (
                bounds(100., height - 24., 40., 20.),
                Placement::Bottom,
                Some(px(4.)),
                point(px(100.), px(height - 52.)),
            ),
            (
                bounds(0., 100., 20., 20.),
                Placement::Top,
                Some(px(8.)),
                point(px(4.), px(68.)),
            ),
        ] {
            let output = measured.clone();
            let request = TooltipRequest::new(trigger, move |_, cx| {
                cx.new(|_| Content(output.clone())).into()
            })
            .with_placement(placement)
            .with_show_delay(Duration::ZERO);
            let request = match offset {
                Some(offset) => request.with_offset(offset),
                None => request,
            };
            measured.set(None);
            cx.update(|window, cx| {
                overlay.update(cx, |overlay, cx| overlay.request_show(request, window, cx));
                window.draw(cx).clear(cx);
            });
            assert_eq!(
                measured.get(),
                Some(Bounds::new(expected, size(px(40.), px(24.))))
            );
        }
    }

    #[gpui::test]
    fn provider_owns_grace_switch_and_dismiss(cx: &mut gpui::TestAppContext) {
        let state = cx.update(|cx| cx.new(|_| TooltipOverlay::new()));
        let cx = cx.add_empty_window();
        cx.update(|window, cx| {
            state.update(cx, |tooltip, cx| {
                tooltip.had_recent_tooltip = true;
                tooltip.request_show(
                    TooltipRequest::new(bounds(0., 0., 20., 20.), |_, _| {
                        panic!("content is not rendered by this lifecycle test")
                    }),
                    window,
                    cx,
                );
            });
        });
        cx.update(|_, cx| assert!(state.read(cx).content.is_some()));

        cx.update(|_, cx| {
            state.update(cx, |tooltip, cx| tooltip.hide(cx));
        });
        cx.update(|_, cx| assert!(state.read(cx).content.is_none()));
    }

    #[gpui::test]
    fn show_delay_follows_defaults_and_request_override(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            TooltipDefaults::new()
                .with_show_delay(Duration::from_millis(100))
                .install(cx)
        });
        // The delayed show updates the overlay in the window it was drawn in.
        let (state, cx) = cx.add_window_view(|_, _| TooltipOverlay::new());
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let request = || {
            TooltipRequest::new(bounds(0., 0., 20., 20.), |_, cx| {
                cx.new(|_| gpui::Empty).into()
            })
        };

        cx.update(|window, cx| {
            state.update(cx, |tooltip, cx| {
                tooltip.request_show(request(), window, cx)
            });
        });
        cx.executor().advance_clock(Duration::from_millis(99));
        cx.run_until_parked();
        cx.update(|_, cx| assert!(state.read(cx).content.is_none()));
        cx.executor().advance_clock(Duration::from_millis(1));
        cx.run_until_parked();
        cx.update(|_, cx| assert!(state.read(cx).content.is_some()));

        cx.update(|_, cx| state.update(cx, |tooltip, cx| tooltip.hide(cx)));
        cx.update(|window, cx| {
            state.update(cx, |tooltip, cx| {
                tooltip.request_show(request().with_show_delay(Duration::ZERO), window, cx);
                assert!(tooltip.content.is_some());
                assert!(tooltip.show_task.is_none());
            });
        });
    }

    #[test]
    fn tooltip_priority_exceeds_popup_layer() {
        assert!(TOOLTIP_PRIORITY > crate::POPUP_PRIORITY);
    }

    #[gpui::test]
    fn disabled_provider_ignores_delayed_and_immediate_requests(cx: &mut gpui::TestAppContext) {
        let state = cx.update(|cx| {
            cx.new(|_| TooltipOverlay {
                enabled: false,
                ..TooltipOverlay::new()
            })
        });
        let cx = cx.add_empty_window();
        for had_recent_tooltip in [false, true] {
            cx.update(|window, cx| {
                state.update(cx, |tooltip, cx| {
                    tooltip.had_recent_tooltip = had_recent_tooltip;
                    tooltip.request_show(
                        TooltipRequest::new(bounds(0., 0., 20., 20.), |_, _| {
                            panic!("disabled tooltips must not build content")
                        }),
                        window,
                        cx,
                    );
                    assert!(tooltip.content.is_none());
                    assert!(tooltip.show_task.is_none());
                    assert!(tooltip.hide_task.is_none());
                    assert_eq!(tooltip.animation_epoch, 0);
                });
            });
        }
    }
}
