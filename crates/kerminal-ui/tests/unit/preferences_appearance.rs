//! 外观控件的选择映射与响应式网格列宽投影回归。
//!
//! @author kongweiguang

use super::{
    BACKGROUND_FIT_CHOICES, BackgroundFit, DENSITY_CHOICES, InterfaceDensity, SettingsGridGap,
    settings_grid_rows,
};

/// 密度按钮的 ID、标签和写入枚举保持同序，避免显示选择与保存值发生错配。
///
/// @author kongweiguang
#[test]
fn density_choices_keep_stable_labels_and_values() {
    assert_eq!(
        DENSITY_CHOICES.map(|choice| choice.id),
        ["density-compact", "density-comfortable", "density-spacious"]
    );
    assert_eq!(
        DENSITY_CHOICES.map(|choice| choice.value),
        [
            InterfaceDensity::Compact,
            InterfaceDensity::Comfortable,
            InterfaceDensity::Spacious,
        ]
    );
    assert_eq!(
        DENSITY_CHOICES.map(|choice| choice.label_zh),
        ["紧凑", "舒适", "宽松"]
    );
    assert_eq!(
        DENSITY_CHOICES.map(|choice| choice.label_en),
        ["Compact", "Comfortable", "Spacious"]
    );
    assert_eq!(
        DENSITY_CHOICES.map(|choice| choice.description_zh),
        ["更紧凑，适合小屏。", "默认留白。", "留白更多。"]
    );
}

/// 验证横向三选卡片网格在不同可读宽度下均分列宽、共享外缘且保持一致列间距。
///
/// @author kongweiguang
#[gpui_kit::test]
fn appearance_choice_grid_distributes_columns_evenly(app: &mut gpui_kit::TestAppContext) {
    use gpui_kit::{Context, InteractiveElement as _, Render, Window, div, prelude::*, px};

    struct ChoiceRow(f32);

    impl Render for ChoiceRow {
        /// 复用生产 `settings_grid_rows`，验证不同视口宽度下三列均分且不溢出父容器。
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let items = ["choice-a", "choice-b", "choice-c"]
                .into_iter()
                .map(|selector| {
                    div()
                        .w_full()
                        .h(px(48.))
                        .debug_selector(move || selector.into())
                        .into_any_element()
                })
                .collect();
            div().w(px(self.0)).child(settings_grid_rows(
                items,
                &[1.0, 1.0, 1.0],
                SettingsGridGap::Compact,
                false,
            ))
        }
    }

    app.update(crate::init);
    for width in [480., 680., 896.] {
        let (_, visual) = app.add_window_view(|_, _| ChoiceRow(width));
        visual.update(|window, cx| window.draw(cx).clear(cx));
        let a = visual.debug_bounds("choice-a").expect("choice-a laid out");
        let b = visual.debug_bounds("choice-b").expect("choice-b laid out");
        let c = visual.debug_bounds("choice-c").expect("choice-c laid out");
        let gap_ab = b.origin.x.as_f32() - a.right().as_f32();
        let gap_bc = c.origin.x.as_f32() - b.right().as_f32();
        assert!(
            (gap_ab - gap_bc).abs() < 0.5,
            "equal gaps at {width}: {gap_ab} vs {gap_bc}"
        );
        assert!(
            (a.size.width.as_f32() - b.size.width.as_f32()).abs() < 1.0
                && (b.size.width.as_f32() - c.size.width.as_f32()).abs() < 1.0,
            "equal column widths at {width}: {a:?} {b:?} {c:?}"
        );
        assert!(
            (c.right().as_f32() - width).abs() < 0.5,
            "grid fits container at {width}"
        );
    }
}

/// 背景铺放选项与既有可见名称和值保持一致，避免存储枚举和卡片顺序错位。
///
/// @author kongweiguang
#[test]
fn background_fit_choices_keep_main_labels_and_order() {
    assert_eq!(
        BACKGROUND_FIT_CHOICES.map(|choice| choice.id),
        ["fit-cover", "fit-contain", "fit-tile"]
    );
    assert_eq!(
        BACKGROUND_FIT_CHOICES.map(|choice| choice.value),
        [
            BackgroundFit::Cover,
            BackgroundFit::Contain,
            BackgroundFit::Tile
        ]
    );
    assert_eq!(
        BACKGROUND_FIT_CHOICES.map(|choice| choice.label_zh),
        ["填充画布", "完整显示", "平铺纹理"]
    );
}
