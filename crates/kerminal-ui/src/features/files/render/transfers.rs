//! The File Panel and Transfer Workbench share information about recent tasks, along with recovery materials that can be accessed as needed.
//!
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};

use gpui_kit::{
    AnyElement, ClickEvent, Context, InteractiveElement as _, IntoElement, SharedString,
    StatefulInteractiveElement as _,
    component::{
        Disableable as _, IconName,
        button::{Button, ButtonVariants as _},
        scroll::ScrollableElement as _,
        tooltip::Tooltip,
    },
    div,
    prelude::*,
    px, relative,
};
use kerminal_core::model::files::{
    TransferFailureKind, TransferKind, TransferPhase, TransferStatus, TransferSummary,
};
use kerminal_core::model::identity::TransferId;

use crate::{locale, theme::ThemeTokens};

use super::{format_size, icon_button, transfer_status};
use crate::features::files::FilesPane;
use crate::features::files::transfer_queue::is_clearable_history;

/// The title itself controls the visibility of the entire list. The buttons maintain their keyboard
/// semantics, and the actions for reclaiming resources and folding items are independent of each
/// other. On the right side of the title, the number of tasks that are in progress, failed, or
/// completed is displayed. For folded items, a prompt indicating hidden activities and recoverable
/// items is still shown. In the final state, resources are released first; unknown submissions
/// continue to be retained. The percentage of bytes used and submission status are calculated for
/// reuse. Upload and download directions are indicated, and temporary storage only reports
/// readiness without pretending to complete the final copy. Narrow columns allow metadata to wrap
/// around to retain complete units. Tasks that are temporarily dragged out do not expose the
/// location of the reclaimed path or the option to retry. When the system’s target has not released
/// the copy, even if temporary storage is successful, a pending reminder is retained, and the
/// history of cancellations cannot be displayed. The daily list only shows tasks that are being
/// transferred and those that need to be recovered, without providing access to archived materials.
/// The evidence for underlying recoveries continues to be stored independently. Cancelable tasks
/// are displayed as paused, with the original task retained. Regular failures use a mechanism to
/// create subsequent retries. Queues and titles include a browser-like interface for viewing files,
/// avoiding overlapping color blocks in the same reading area. Failure cards only offer a single
/// eligible retry or resend option; unknown submissions cannot trigger retries. Failure and
/// cancellation only display business results and specific reasons. Internal reclaim actions are
/// handled sequentially, and the expiration rate is not displayed in the final state. Queues use
/// about one-third of the panel’s height, with short windows prioritizing the file browsing area.
/// All tasks can still be scrolled through. Empty queues only retain the title, while resends and
/// retries use icons and hover descriptions to avoid duplicate text clutching the task content.
/// Empty lists do not add any placeholder text when read. During the resend process, the original
/// button is disabled, and a waiting status is displayed in place.
///
/// @author kongweiguang
pub(super) fn render_transfers(
    pane: &mut FilesPane,
    theme: ThemeTokens,
    cx: &mut Context<FilesPane>,
) -> AnyElement {
    let compact_layout = pane.compact_layout;
    let projection =
        project_transfer_queue(&pane.transfer_rows, pane.queue.history_expanded, |id| {
            pane.transfers.is_drag_staging_pending_delivery(id)
        });
    let hidden_attention =
        hidden_attention_count(&pane.transfer_rows, &pane.transfer_recovery_rows, |id| {
            pane.transfers.is_drag_staging_pending_delivery(id)
        });
    let has_clearable_recovery =
        orphan_recovery_records(&pane.transfer_recovery_rows, &pane.transfer_rows)
            .iter()
            .any(|record| record.can_dismiss_without_live_task());
    let recovery_rows = if pane.queue.history_expanded {
        pane.transfer_recovery_rows
            .iter()
            .filter(|record| recovery_needs_attention(record))
            .cloned()
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let rows = projection.visible_rows;
    // The same transfer is associated with real-time summaries and recovery records using a stable TransferId. Only one card is rendered.
    let recovery_by_id = recovery_rows
        .iter()
        .map(|record| (record.id.clone(), record))
        .collect::<BTreeMap<_, _>>();
    let clearing_history = pane
        .queue
        .is_clearing_for_origin(pane.transfer_origin.as_ref());
    let has_scope_selector = pane.has_transfer_scope_selector();
    let action_btn_size = theme.metrics.icon_size + theme.metrics.gap;
    let detail_indent = theme.metrics.icon_size + theme.metrics.gap;
    // The empty state is determined solely by the actual renderable content. During background updates or cleanup processes, no fake expanded states are created to avoid flickering of arrows, bottom borders, and lists.
    let empty_queue = pane.queue.recovery_list_error.is_none()
        && pane.transfer_rows.is_empty()
        && !pane
            .transfer_recovery_rows
            .iter()
            .any(recovery_needs_attention)
        && projection.active_or_attention_count == 0
        && projection.clearable_history_count == 0;
    let list_scroll = pane.queue.list_scroll.clone();
    let mut list = div()
        .id("files-transfer-list")
        .debug_selector(|| "rr-files-transfer-list".into())
        .w_full()
        .min_h_0()
        .flex()
        .flex_col()
        .overflow_y_scroll()
        .track_scroll(&list_scroll);
    let title = locale::text("传输", "Transfers");
    let queue_counts = transfer_queue_count_label(&pane.transfer_rows);
    let recovery_attention = pane
        .transfer_recovery_rows
        .iter()
        .any(recovery_needs_attention);
    let meta = |label: SharedString, tone: gpui_kit::Hsla| {
        let tooltip = label.clone();
        div()
            .id("files-transfer-queue-meta")
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .font_weight(gpui_kit::FontWeight::NORMAL)
            .text_color(tone)
            .when(!has_scope_selector, |el| el.text_right())
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            .child(label)
    };
    let mut history_content = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(theme.metrics.gap)
        .text_size(theme.text_xs)
        .font_weight(gpui_kit::FontWeight::SEMIBOLD);
    // An empty queue contains no items that can be displayed. Therefore, it’s not possible to retain those “arrows” that are supposed to indicate directions, since they would simply flip around without any actual content being displayed.
    if !empty_queue {
        history_content =
            history_content.child(div().flex_shrink_0().text_color(theme.accent).child(
                if pane.queue.history_expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                },
            ));
    }
    history_content = history_content.child(div().flex_shrink_0().child(title));
    history_content = if empty_queue {
        history_content.child(meta(locale::text("暂无任务", "No tasks"), theme.muted))
    } else if !pane.queue.history_expanded && pane.queue.recovery_list_error.is_some() {
        history_content.child(meta(
            locale::text("恢复列表读取失败", "Recovery list failed"),
            theme.warning,
        ))
    } else if !pane.queue.history_expanded && hidden_attention > 0 {
        history_content.child(meta(
            locale::text(
                format!("{hidden_attention} 项进行中或待处理"),
                format!("{hidden_attention} active or needs attention"),
            ),
            theme.warning,
        ))
    } else if !pane.transfer_rows.is_empty() {
        history_content.child(meta(queue_counts, theme.muted))
    } else if recovery_attention {
        history_content.child(meta(
            locale::text("待处理恢复", "Recovery pending"),
            theme.warning,
        ))
    } else {
        history_content.child(div().flex_1())
    };
    let history_control: AnyElement = if empty_queue {
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .items_center()
            .child(history_content)
            .into_any_element()
    } else {
        Button::new("files-transfer-history")
            .compact()
            .ghost()
            .px_0()
            .flex_1()
            .min_w_0()
            .h_full()
            .debug_selector(|| "rr-files-transfer-history".into())
            .accessibility_label(if pane.queue.history_expanded {
                locale::text("收起传输列表", "Collapse transfers")
            } else {
                locale::text("展开传输列表", "Expand transfers")
            })
            .child(history_content)
            .on_click(cx.listener(|pane, _: &ClickEvent, _, cx| pane.toggle_transfer_history(cx)))
            .into_any_element()
    };
    let expanded_with_content = pane.queue.history_expanded && !empty_queue;
    let mut header = div()
        .id("files-transfer-queue-header")
        .w_full()
        .h(theme.metrics.row_height)
        .flex_shrink_0()
        .px(theme.metrics.panel_padding)
        .gap(theme.metrics.gap)
        .flex()
        .items_center()
        .when(expanded_with_content, |header| {
            header.border_b_1().border_color(theme.border)
        })
        .child(history_control);
    if has_scope_selector {
        let all = matches!(
            pane.transfer_query_scope,
            kerminal_core::transfers::TransferQueryScope::All
        );
        header = header.child(
            crate::ui_surface::segmented_tab_bar(theme)
                .id("files-transfer-scope-tabs")
                .child(render_transfer_scope_button(
                    "files-transfer-scope-all",
                    locale::text("全部", "All"),
                    locale::text("显示全部来源的传输", "Show transfers from all sources"),
                    all,
                    theme,
                    cx.listener(|pane, _: &ClickEvent, _, cx| {
                        pane.set_transfer_query_scope(
                            kerminal_core::transfers::TransferQueryScope::All,
                            cx,
                        );
                    }),
                ))
                .child(render_transfer_scope_button(
                    "files-transfer-scope-current",
                    locale::text("当前来源", "Current source"),
                    locale::text(
                        "仅显示当前传输台的传输",
                        "Show transfers from this transfer workbench",
                    ),
                    !all,
                    theme,
                    cx.listener(|pane, _: &ClickEvent, _, cx| {
                        pane.set_transfer_query_scope(pane.current_source_scope.clone(), cx);
                    }),
                )),
        );
    }
    if clearing_history {
        header =
            header.child(
                transfer_action_button(
                    "files-transfer-clear-completed-cancel",
                    action_btn_size,
                    IconName::Close,
                    locale::text("正在清理，点击取消", "Clearing; click to cancel"),
                    locale::text("取消清理", "Cancel cleanup"),
                    false,
                    false,
                )
                .on_click(cx.listener(|pane, _: &ClickEvent, _, cx| {
                    pane.cancel_completed_transfer_history(cx)
                })),
            );
    } else if !matches!(
        pane.transfer_query_scope,
        kerminal_core::transfers::TransferQueryScope::All
    ) && !pane.transfer_rows_stale_for_scope
        && (projection.clearable_history_count > 0 || has_clearable_recovery)
    {
        let clear_label = locale::text(
            "清理已结束记录（保留暂停与待核对项）",
            "Clear finished transfers (keeps paused and pending items)",
        );
        header =
            header.child(
                transfer_action_button(
                    "files-transfer-clear-completed",
                    action_btn_size,
                    gpui_kit::assets::IconName::Trash,
                    clear_label.clone(),
                    clear_label,
                    false,
                    pane.queue.has_pending_retry()
                        || pane.queue.has_pending_discard()
                        || pane.queue.is_clearing_history(),
                )
                .debug_selector(|| "rr-files-transfer-clear".into())
                .on_click(cx.listener(|pane, _: &ClickEvent, _, cx| {
                    pane.clear_completed_transfer_history(cx)
                })),
            );
    }
    let mut rendered_item_count = 0usize;
    if let Some(error) = &pane.queue.recovery_list_error {
        let message = locale::text(
            format!("恢复材料列表读取失败：{error}"),
            format!("Recovery list could not be read: {error}"),
        );
        let retry_button = Button::new("files-transfer-recovery-list-retry")
            .compact()
            .ghost()
            .flex_shrink_0()
            .label(locale::text("重试恢复列表", "Retry recovery list"))
            .icon(IconName::RefreshCw)
            .loading(pane.queue.recovery_list_loading)
            .loading_icon(IconName::RefreshCw)
            .disabled(pane.queue.recovery_list_loading)
            .on_click(cx.listener(|pane, _: &ClickEvent, _, cx| pane.reload_transfers(cx)));
        let error_row = if compact_layout {
            div()
                .id("files-transfer-recovery-list-error")
                .w_full()
                .px(theme.metrics.panel_padding)
                .py(theme.metrics.gap)
                .flex()
                .flex_col()
                .items_start()
                .gap(theme.metrics.gap)
                .text_size(theme.text_xs)
                .child(div().w_full().text_color(theme.warning).child(message))
                .child(retry_button)
        } else {
            let tooltip_message = message.clone();
            div()
                .id("files-transfer-recovery-list-error")
                .w_full()
                .px(theme.metrics.panel_padding)
                .py(theme.metrics.gap)
                .flex()
                .items_center()
                .gap(theme.metrics.gap)
                .text_size(theme.text_xs)
                .child(
                    div()
                        .id("files-transfer-recovery-list-error-message")
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .text_color(theme.warning)
                        .tooltip(move |window, cx| {
                            Tooltip::new(tooltip_message.clone()).build(window, cx)
                        })
                        .child(message),
                )
                .child(retry_button)
        };
        rendered_item_count += 1;
        list = list.child(error_row);
    }

    for summary in rows {
        let id = summary.id.clone();
        let retry_id = id.clone();
        let discard_id = id.clone();
        let locate_id = id.clone();
        let recovery = recovery_by_id.get(&id).copied();
        let drag_staging = pane.transfers.is_drag_staging(&id);
        let direction = if drag_staging {
            locale::text("拖出准备", "Prepare drag")
        } else {
            match (&summary.request.source, &summary.request.destination) {
                (kerminal_core::model::files::FileEndpoint::Local { .. }, destination)
                    if !matches!(
                        destination,
                        kerminal_core::model::files::FileEndpoint::Local { .. }
                    ) =>
                {
                    locale::text("上传", "Upload")
                }
                (source, kerminal_core::model::files::FileEndpoint::Local { .. })
                    if !matches!(
                        source,
                        kerminal_core::model::files::FileEndpoint::Local { .. }
                    ) =>
                {
                    locale::text("下载", "Download")
                }
                _ => locale::text("复制", "Copy"),
            }
        };
        // The recovery records have been confirmed and submitted. In case of any uncertainties, follow those records accordingly. Avoid writing “Failed” on the same card, as it may lead to confusion.
        let commit_unknown = summary.failure_kind == Some(TransferFailureKind::CommitUnknown)
            || recovery.is_some_and(|recovery| recovery.commit_unknown);
        let status =
            transfer_status_phase_label(direction.as_ref(), summary, drag_staging, commit_unknown);
        let safe_error = summary.safe_error.clone().unwrap_or_default();
        let source_name = super::endpoint_name(&summary.request.source)
            .unwrap_or_else(|| locale::text("文件", "File").to_string());
        let source_detail = pane.target_names.endpoint_detail(&summary.request.source);
        let destination = summary
            .actual_destination
            .as_ref()
            .unwrap_or(&summary.request.destination);
        let destination_name = super::endpoint_name(destination)
            .unwrap_or_else(|| locale::text("目标", "Destination").to_string());
        let show_destination_name = destination_name != source_name;
        let destination_tooltip = pane.target_names.endpoint_detail(destination);
        let source_tooltip = if drag_staging {
            source_detail
        } else {
            format!("{source_detail} → {destination_tooltip}")
        };
        let destination_location_tooltip = destination_tooltip.clone();
        let destination_for_location = destination.clone();
        let progress = summary
            .total_bytes
            .map(|total| {
                format!(
                    "{} / {}",
                    format_size(Some(summary.bytes_transferred)),
                    format_size(Some(total))
                )
            })
            .unwrap_or_else(|| format_size(Some(summary.bytes_transferred)));
        let percent = transfer_percent(summary);
        let paused = is_paused(summary);
        let show_progress_bar = (!is_terminal(summary.status) || paused) && percent.is_some();
        let compact_terminal_row = matches!(
            summary.status,
            TransferStatus::Succeeded
                | TransferStatus::Unchanged
                | TransferStatus::Skipped
                | TransferStatus::Cancelled
        ) && !paused
            && !summary.cleanup_pending
            && !summary.partial_commit
            && safe_error.is_empty()
            && !commit_unknown;
        let has_top_border = rendered_item_count > 0;
        rendered_item_count += 1;
        let transfer_selector = format!("rr-files-transfer-{}", summary.id);
        let mut item = div()
            .id(format!("files-transfer-{}", summary.id))
            .debug_selector(move || transfer_selector.clone())
            .w_full()
            .px(theme.metrics.panel_padding)
            .py(if compact_terminal_row {
                theme.metrics.gap / 2.
            } else {
                theme.metrics.gap
            })
            .flex()
            .flex_col()
            .gap(theme.metrics.gap / 2.)
            .when(has_top_border, |row| {
                row.border_t_1().border_color(theme.border)
            });
        let status_icon = match summary.status {
            TransferStatus::Cancelled if paused => IconName::Pause,
            TransferStatus::Succeeded | TransferStatus::Unchanged | TransferStatus::Skipped => {
                IconName::CircleCheck
            }
            TransferStatus::Failed | TransferStatus::Cancelled => IconName::CircleAlert,
            _ => IconName::LoaderCircle,
        };
        let status_tone = if summary.cleanup_pending {
            theme.warning
        } else {
            match summary.status {
                TransferStatus::Cancelled if paused => theme.muted,
                TransferStatus::Succeeded | TransferStatus::Unchanged | TransferStatus::Skipped => {
                    theme.success
                }
                TransferStatus::Failed | TransferStatus::Cancelled => theme.error,
                _ => theme.accent,
            }
        };
        let mut title = div()
            .w_full()
            .flex()
            .items_center()
            .gap(theme.metrics.gap)
            .text_size(theme.text_xs)
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(status_tone)
                    .child(status_icon),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .overflow_hidden()
                    .text_color(theme.foreground)
                    .child(
                        div()
                            .id(format!("files-transfer-source-{}", summary.id))
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .text_ellipsis()
                            .tooltip(move |window, cx| {
                                Tooltip::new(source_tooltip.clone()).build(window, cx)
                            })
                            .child(source_name),
                    )
                    .when(show_destination_name, |names| {
                        names
                            .child(div().flex_shrink_0().text_color(theme.subtle).child("→"))
                            .child(
                                div()
                                    .id(format!("files-transfer-destination-{}", summary.id))
                                    .min_w_0()
                                    .flex_1()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(destination_tooltip.clone()).build(window, cx)
                                    })
                                    .child(destination_name),
                            )
                    }),
            );
        if compact_terminal_row {
            let compact_meta_label = match summary.status {
                TransferStatus::Succeeded => {
                    let size_label =
                        format_size(summary.total_bytes.or(Some(summary.bytes_transferred)));
                    if size_label.is_empty() {
                        transfer_status(summary.status).to_string()
                    } else {
                        format!("{} · {size_label}", transfer_status(summary.status))
                    }
                }
                _ => transfer_status(summary.status).to_string(),
            };
            let compact_meta_tooltip = status.clone();
            let percent_selector = format!("rr-files-transfer-percent-{}", summary.id);
            title = title.child(
                div()
                    .id(format!("files-transfer-status-{}", summary.id))
                    .debug_selector(move || percent_selector.clone())
                    .flex_shrink_0()
                    .text_color(status_tone)
                    .tooltip(move |window, cx| {
                        Tooltip::new(compact_meta_tooltip.clone()).build(window, cx)
                    })
                    .child(compact_meta_label),
            );
        }
        if !drag_staging
            && !matches!(
                summary.status,
                TransferStatus::Failed | TransferStatus::Cancelled
            )
        {
            let locate_label = locale::text("定位目标目录", "Show destination folder");
            let locate_tooltip = format!("{locate_label}\n{destination_location_tooltip}");
            let locate_button = crate::ui_button::icon_button(
                format!("files-locate-destination-{}", summary.id),
                gpui_kit::assets::IconName::Locate,
                locate_label.clone(),
            )
            .size(action_btn_size)
            .on_click(cx.listener(move |pane, _: &ClickEvent, _, cx| {
                if pane.transfer_rows.iter().any(|row| row.id == locate_id) {
                    pane.locate_transfer_destination(destination_for_location.clone(), cx)
                }
            }));
            title = title.child(
                div()
                    .id(format!("files-locate-tooltip-{}", summary.id))
                    .size(action_btn_size)
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .tooltip(move |window, cx| {
                        Tooltip::new(locate_tooltip.clone()).build(window, cx)
                    })
                    .child(locate_button),
            );
        }
        let speed = (!is_terminal(summary.status) && summary.speed_bytes_per_second > 0)
            .then(|| format!("{}/s", format_size(Some(summary.speed_bytes_per_second))));
        let resume_label =
            can_resume_transfer(summary).then(|| locale::text("可续传", "Resumable"));
        let retrying = pane.queue.is_retrying_transfer(&summary.id);
        let discarding = pane.queue.is_discarding_transfer(&summary.id);

        if (summary.retryable || can_resume_transfer(summary))
            && summary.retry_successor.is_none()
            && matches!(
                summary.status,
                TransferStatus::Failed | TransferStatus::Cancelled
            )
            && !drag_staging
            && !commit_unknown
        {
            let resume = can_resume_transfer(summary);
            let retry_label = if resume {
                locale::text("继续传输", "Resume transfer")
            } else {
                locale::text("重试传输", "Retry transfer")
            };
            title = title.child(
                transfer_action_button(
                    format!("files-retry-{}", summary.id),
                    action_btn_size,
                    if resume {
                        IconName::Play
                    } else {
                        IconName::RefreshCw
                    },
                    retry_label.clone(),
                    retry_label,
                    retrying,
                    retrying || discarding || pane.queue.is_clearing_history(),
                )
                .on_click(cx.listener(move |pane, _: &ClickEvent, _, cx| {
                    pane.retry_transfer(retry_id.clone(), resume, cx)
                })),
            );
        }
        if paused && summary.retry_successor.is_none() && !drag_staging && !commit_unknown {
            let discard_label = if discarding {
                locale::text("正在放弃暂停任务…", "Discarding paused transfer…")
            } else {
                locale::text(
                    "放弃并移除此暂停任务（同时清理断点）",
                    "Discard paused transfer (clears checkpoint)",
                )
            };
            let discard_selector = format!("rr-files-transfer-discard-{}", summary.id);
            title = title.child(
                transfer_action_button(
                    format!("files-discard-{}", summary.id),
                    action_btn_size,
                    gpui_kit::assets::IconName::Trash,
                    discard_label.clone(),
                    discard_label,
                    discarding,
                    discarding || retrying || pane.queue.is_clearing_history(),
                )
                .debug_selector(move || discard_selector.clone())
                .on_click(cx.listener(move |pane, _: &ClickEvent, _, cx| {
                    pane.discard_paused_transfer(discard_id.clone(), cx)
                })),
            );
        }
        if !is_terminal(summary.status) {
            let pause = !drag_staging && can_pause_transfer(summary);
            let cancelling = summary.status == TransferStatus::Cancelling
                || pane.queue.is_cancelling_transfer(&summary.id);
            let cancel_label = if cancelling {
                locale::text("正在取消传输…", "Cancelling transfer…")
            } else if pause {
                locale::text("暂停传输", "Pause transfer")
            } else {
                locale::text("取消传输", "Cancel transfer")
            };
            title = title.child(
                icon_button(
                    format!("files-cancel-{}", summary.id),
                    if pause {
                        IconName::Pause
                    } else {
                        IconName::Close
                    },
                    cancel_label,
                    cancelling,
                )
                .size(action_btn_size)
                .loading(cancelling)
                .on_click(cx.listener(move |pane, _: &ClickEvent, _, cx| {
                    pane.cancel_transfer(id.clone(), cx)
                })),
            );
        }
        item = item.child(title);
        if !compact_terminal_row {
            let speed_selector = format!("rr-files-transfer-speed-{}", summary.id);
            let status_tooltip = status.clone();
            item = item.child(
                div()
                    .ml(detail_indent)
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .text_size(theme.text_xs)
                    .child(
                        div()
                            .id(format!("files-transfer-status-{}", summary.id))
                            .flex_1()
                            .min_w_16()
                            .overflow_hidden()
                            .text_color(status_tone)
                            .text_ellipsis()
                            .tooltip(move |window, cx| {
                                Tooltip::new(status_tooltip.clone()).build(window, cx)
                            })
                            .child(status),
                    )
                    .child(
                        div()
                            .debug_selector({
                                let selector = format!("rr-files-transfer-percent-{}", summary.id);
                                move || selector.clone()
                            })
                            .flex_shrink_0()
                            .text_color(theme.foreground)
                            .child(
                                percent
                                    .map(|value| format!("{value}%"))
                                    .unwrap_or_else(|| "—".into()),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(theme.subtle)
                            .child(progress),
                    )
                    .when_some(speed, |row, speed| {
                        row.child(
                            div()
                                .id(speed_selector.clone())
                                .debug_selector(move || speed_selector)
                                .flex_shrink_0()
                                .text_color(theme.subtle)
                                .child(speed),
                        )
                    })
                    .when_some(resume_label, |row, resume| {
                        row.child(div().flex_shrink_0().text_color(theme.accent).child(resume))
                    }),
            );
        }
        if show_progress_bar && let Some(percent) = percent {
            item = item.child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .child(div().w(detail_indent).flex_shrink_0())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h(px(3.))
                            .rounded_full()
                            .bg(theme.muted.opacity(0.16))
                            .child(
                                div()
                                    .w(relative(f32::from(percent) / 100.0))
                                    .h(px(3.))
                                    .rounded_full()
                                    .bg(status_tone),
                            ),
                    ),
            );
        }
        if summary.partial_commit {
            item = item.child(transfer_detail_line(
                detail_indent,
                theme.text_xs,
                theme.warning,
                format!(
                    "{} {} · {}",
                    locale::text("已确认目标项", "Confirmed target items"),
                    summary.commit_summary.committed_entries(),
                    format_size(Some(summary.commit_summary.committed_bytes()))
                ),
            ));
        }
        if !safe_error.is_empty() {
            item = item.child(transfer_detail_line(
                detail_indent,
                theme.text_xs,
                theme.error,
                safe_error,
            ));
        }
        if summary.cleanup_pending
            && !matches!(
                summary.status,
                TransferStatus::Failed | TransferStatus::Cancelled
            )
            && recovery.is_none_or(|recovery| !recovery.commit_unknown)
        {
            item = item.child(transfer_detail_line(
                detail_indent,
                theme.text_xs,
                theme.warning,
                locale::text(
                    "数据状态已确定，资源仍待清理。",
                    "Data result is final; resource cleanup is pending.",
                ),
            ));
        }
        list = list.child(item);
    }

    // The recovered records only cover those orphan tasks that lack real-time summaries. The same transmission is listed as one single entry in the results.
    for recovery in orphan_recovery_records(&recovery_rows, &pane.transfer_rows) {
        let id = recovery.id.clone();
        let destination = recovery
            .actual_destination
            .clone()
            .unwrap_or(recovery.request.destination.clone());
        let label = super::endpoint_name(&destination)
            .unwrap_or_else(|| locale::text("原目标", "Original destination").to_string());
        let label = if recovery.drag_staging {
            format!("{} · {label}", locale::text("拖出准备", "Drag preparation"))
        } else {
            label
        };
        let destination_tooltip = pane.target_names.endpoint_detail(&destination);
        let dismiss_id = id.clone();
        let dismissing = pane.queue.is_dismissing_recovery(&id);
        let dismiss_label = if dismissing {
            locale::text("正在删除记录…", "Deleting record…")
        } else if recovery.can_dismiss_without_live_task() {
            locale::text(
                "删除该恢复记录；证据仍保留在归档",
                "Delete this recovery record; evidence stays archived",
            )
        } else {
            locale::text(
                "删除该恢复记录；仍含待处理材料，证据保留在归档",
                "Delete this recovery record; unfinished material remains and evidence stays archived",
            )
        };
        // Artificial deletion only removes individual evidence items. Unknown submissions, breakpoints, and other pending tasks remain in the cold storage directory. The operation is also rejected by the application layer.
        let dismiss_button = transfer_action_button(
            format!("files-transfer-dismiss-{id}"),
            action_btn_size,
            gpui_kit::assets::IconName::Trash,
            dismiss_label.clone(),
            dismiss_label,
            dismissing,
            dismissing,
        )
        .debug_selector({
            let selector = format!("rr-files-transfer-dismiss-{id}");
            move || selector.clone()
        })
        .on_click(cx.listener(move |pane, _: &ClickEvent, _, cx| {
            pane.dismiss_transfer_recovery(dismiss_id.clone(), cx)
        }));
        let has_top_border = rendered_item_count > 0;
        rendered_item_count += 1;
        list = list.child(
            div()
                .px(theme.metrics.panel_padding)
                .py(theme.metrics.gap)
                .when(has_top_border, |row| {
                    row.border_t_1().border_color(theme.border)
                })
                .flex()
                .flex_col()
                .gap(theme.metrics.gap / 2.)
                .text_size(theme.text_xs)
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(theme.metrics.gap)
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(theme.warning)
                                .child(IconName::CircleAlert),
                        )
                        .child(
                            div()
                                .id(format!("recovery-destination-{id}"))
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .tooltip(move |window, cx| {
                                    Tooltip::new(destination_tooltip.clone()).build(window, cx)
                                })
                                .child(label),
                        )
                        .child(dismiss_button),
                )
                .child(div().ml(detail_indent).text_color(theme.warning).child(
                    if recovery.commit_unknown {
                        locale::text(
                            "提交结果未知，请手动核对目标。",
                            "Commit result unknown; inspect the destination manually.",
                        )
                    } else {
                        locale::text(
                            "上次传输的结果不可用。",
                            "The previous transfer result is unavailable.",
                        )
                    },
                )),
        );
    }

    let scrollable_list = div()
        .relative()
        .flex_1()
        .w_full()
        .min_h_0()
        .flex()
        .overflow_hidden()
        .child(list)
        .vertical_scrollbar(&list_scroll);

    div()
        .id("files-transfer-queue")
        .debug_selector(|| "files-transfer-queue".into())
        .w_full()
        .max_h(relative(0.35))
        .min_h_0()
        .flex()
        .flex_col()
        .overflow_hidden()
        .border_t_1()
        .border_color(theme.border)
        .child(header)
        .when(expanded_with_content, |queue| queue.child(scrollable_list))
        .into_any_element()
}

/// Unified design standards for the compact size of transfer queue and individual icon buttons, including tooltips, accessible names, and rules governing the display of busy states.
///
/// @author kongweiguang
fn transfer_action_button(
    id: impl Into<gpui_kit::ElementId>,
    size: gpui_kit::Pixels,
    icon: impl Into<gpui_kit::component::Icon>,
    tooltip: SharedString,
    accessibility_label: SharedString,
    loading: bool,
    disabled: bool,
) -> Button {
    Button::new(id)
        .compact()
        .ghost()
        .size(size)
        .flex_shrink_0()
        .icon(icon)
        .tooltip(tooltip)
        .accessibility_label(accessibility_label)
        .loading(loading)
        .disabled(disabled)
}

/// The text for transmission details/warnings/errors has been adjusted to use uniform indentation. All additional text elements are now aligned with the left edge of the title and body text.
///
/// @author kongweiguang
fn transfer_detail_line(
    indent: gpui_kit::Pixels,
    text_size: gpui_kit::Pixels,
    color: gpui_kit::Hsla,
    text: impl IntoElement,
) -> impl IntoElement {
    div()
        .ml(indent)
        .text_size(text_size)
        .text_color(color)
        .child(text)
}

/// The range switching button of the shared transfer panel, combined with
/// `ui_surface::segmented_tab_bar`, enables concentric rounded corners, centered whitespace, and
/// uniform font sizes. The button height scales synchronously with the density `row_height`,
/// avoiding cutting off or awkwardly overlapping the selected background color in the compact
/// sidebar.
///
/// @author kongweiguang
fn render_transfer_scope_button(
    id: &'static str,
    label: SharedString,
    description: SharedString,
    selected: bool,
    theme: ThemeTokens,
    on_click: impl Fn(&ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> Button {
    // Optical fine-tuning: With a 2px gap between the segments of the tab bar, and a title bar height of 32/36/40px. Additionally, 3px of breathing space is reserved above and below the elements.
    let segment_height = (theme.metrics.row_height - px(10.)).max(theme.metrics.icon_size);
    Button::new(id)
        .compact()
        .ghost()
        .tab_stop(true)
        .flex_shrink_0()
        .h(segment_height)
        .p_0()
        .rounded(theme.radius_sm)
        .toggled(selected)
        .debug_selector(move || id.into())
        .accessibility_label(description.clone())
        .tooltip(description)
        .child(
            div()
                .h_full()
                .rounded(theme.radius_sm)
                .flex()
                .items_center()
                .justify_center()
                .px(theme.metrics.gap * 0.75)
                .when(selected, |element| element.bg(theme.panel))
                .text_size(theme.text_xs)
                .line_height(relative(1.25))
                .font_weight(if selected {
                    gpui_kit::FontWeight::MEDIUM
                } else {
                    gpui_kit::FontWeight::NORMAL
                })
                .text_color(if selected {
                    theme.foreground
                } else {
                    theme.muted
                })
                .whitespace_nowrap()
                .child(label),
        )
        .on_click(on_click)
}

/// On the right side of the title, each task can be categorized as either in progress, failed,
/// paused, canceled, or completed. Tasks that are paused but can still be resent need to be handled
/// by the user. Pauses cannot be counted together with the final states. Null values do not occupy
/// any position; an empty queue clearly indicates that there are no tasks available.
///
/// @author kongweiguang
fn transfer_queue_count_label(summaries: &[TransferSummary]) -> SharedString {
    let mut active = 0usize;
    let mut failed = 0usize;
    let mut paused = 0usize;
    let mut cancelled = 0usize;
    let mut completed = 0usize;
    for summary in summaries {
        match summary.status {
            TransferStatus::Failed => failed += 1,
            TransferStatus::Cancelled if is_paused(summary) => paused += 1,
            TransferStatus::Cancelled => cancelled += 1,
            TransferStatus::Succeeded | TransferStatus::Skipped | TransferStatus::Unchanged => {
                completed += 1;
            }
            _ => active += 1,
        }
    }
    let counts = [
        (active, "进行中", "active"),
        (failed, "失败", "failed"),
        (paused, "已暂停", "paused"),
        (cancelled, "已取消", "canceled"),
        (completed, "已完成", "completed"),
    ];
    let parts = counts
        .into_iter()
        .filter(|(count, _, _)| *count > 0)
        .map(|(count, zh, en)| {
            locale::text(format!("{count} {zh}"), format!("{count} {en}")).to_string()
        })
        .collect::<Vec<_>>();
    if parts.is_empty() {
        locale::text("暂无任务", "No tasks")
    } else {
        parts.join(" · ").into()
    }
}

/// The number of convergences and state statistics are displayed in the order corresponding to the authoritative queue entry numbers.
///
/// @author kongweiguang
struct TransferQueueProjection<'a> {
    visible_rows: Vec<&'a TransferSummary>,
    clearable_history_count: usize,
    active_or_attention_count: usize,
}

/// Fold the hidden list, but keep track of various status statistics and clear the gate. Unfold it
/// to display in the original queue order. The success of dragging out for temporary storage only
/// indicates that the preparation on this machine is complete. If the system target still exists,
/// it cannot be considered as a normal completed task.
///
/// @author kongweiguang
fn project_transfer_queue(
    summaries: &[TransferSummary],
    history_expanded: bool,
    pending_delivery: impl Fn(&TransferId) -> bool,
) -> TransferQueueProjection<'_> {
    let clearable_history_count = summaries
        .iter()
        .filter(|summary| is_clearable_history(summary) && !pending_delivery(&summary.id))
        .count();
    let active_or_attention_count = summaries
        .iter()
        .filter(|summary| needs_attention_or_is_active(summary) || pending_delivery(&summary.id))
        .count();
    let visible_rows = if history_expanded {
        summaries.iter().collect()
    } else {
        Vec::new()
    };

    TransferQueueProjection {
        visible_rows,
        clearable_history_count,
        active_or_attention_count,
    }
}

/// Only one card can be associated with the same TransferId. Recovery records are listed separately
/// only when there is a lack of real-time summaries. Otherwise, their details are combined with
/// those of other cards. Duplicate entries would result in two different versions of the same task
/// being recorded.
///
/// @author kongweiguang
fn orphan_recovery_records<'a>(
    recovery: &'a [kerminal_core::transfers::TransferRecoveryRecord],
    summaries: &[TransferSummary],
) -> Vec<&'a kerminal_core::transfers::TransferRecoveryRecord> {
    let summary_ids = summaries
        .iter()
        .map(|summary| &summary.id)
        .collect::<BTreeSet<_>>();
    recovery
        .iter()
        .filter(|record| !summary_ids.contains(&record.id))
        .collect()
}

/// Only counts those activities that are hidden due to folding, system transitions, or recovery actions. The summary and recovery records for the same task cannot be counted twice.
///
/// @author kongweiguang
fn hidden_attention_count(
    summaries: &[TransferSummary],
    recovery: &[kerminal_core::transfers::TransferRecoveryRecord],
    pending_delivery: impl Fn(&TransferId) -> bool,
) -> usize {
    summaries
        .iter()
        .filter(|summary| needs_attention_or_is_active(summary) || pending_delivery(&summary.id))
        .map(|summary| &summary.id)
        .chain(
            recovery
                .iter()
                .filter(|record| recovery_needs_attention(record))
                .map(|record| &record.id),
        )
        .collect::<BTreeSet<_>>()
        .len()
}

/// The archived browsing has been removed, but the old records still need to be cleaned up. It is necessary for these records to remain visible so as not to hide any recovery items that cannot be completed.
///
/// @author kongweiguang
pub(super) fn recovery_needs_attention(
    record: &kerminal_core::transfers::TransferRecoveryRecord,
) -> bool {
    !record.archived
        || record.cleanup_pending
        || record.checkpoint.is_some()
        || !record.staging_ownership.is_empty()
}

/// Even if a submission is marked as “Failed”, it still needs to be verified. It cannot be treated as a ordinary historical record that can be easily deleted.
///
/// @author kongweiguang
fn needs_attention_or_is_active(summary: &TransferSummary) -> bool {
    !is_terminal(summary.status)
        || summary.cleanup_pending
        || is_unknown_commit(summary)
        || is_paused(summary)
}

/// Only cancellations supported by trusted checkpoints will be retained as paused. Regular cancellations do not guarantee subsequent resumption of the transfer.
///
/// @author kongweiguang
fn is_paused(summary: &TransferSummary) -> bool {
    summary.status == TransferStatus::Cancelled && summary.resumable
}

/// Trusted breakpoints can only be used by tasks that have not yet produced any subsequent tasks. This prevents old cards from displaying entries that would inevitably be rejected by the application layer.
///
/// @author kongweiguang
fn can_resume_transfer(summary: &TransferSummary) -> bool {
    summary.resumable
        && summary.retry_successor.is_none()
        && matches!(
            summary.status,
            TransferStatus::Cancelled | TransferStatus::Failed
        )
}

/// Only those active single files that have been confirmed but not yet submitted can be paused.
///
/// @author kongweiguang
fn can_pause_transfer(summary: &TransferSummary) -> bool {
    summary.request.kind == TransferKind::File
        && summary.status == TransferStatus::Transferring
        && summary.phase != Some(TransferPhase::Committing)
        && summary.bytes_transferred > 0
}

/// The submission results are identified as unknown through the analysis of domain-related errors. This helps to avoid making decisions based on incorrect information regarding whether a record should be deleted or not.
///
/// @author kongweiguang
fn is_unknown_commit(summary: &TransferSummary) -> bool {
    summary.failure_kind == Some(TransferFailureKind::CommitUnknown)
}

/// All states other than success and active phases are determined together. Pending tasks are displayed separately, under the "cleanup_pending" category.
///
/// @author kongweiguang
fn is_terminal(status: TransferStatus) -> bool {
    matches!(
        status,
        TransferStatus::Succeeded
            | TransferStatus::Skipped
            | TransferStatus::Unchanged
            | TransferStatus::Failed
            | TransferStatus::Cancelled
    )
}

/// Only when all tasks have been successfully completed will a confirmation message be displayed.
/// The total number of tasks that have not been completed remains unknown. Even if the required
/// bytes are met for successful tasks, 100% completion will not be indicated. Using wide integers
/// helps prevent overflows during calculations involving large file sizes. The value used in the
/// progress bar is the same as that used for indicating task completion.
///
/// @author kongweiguang
fn transfer_percent(summary: &TransferSummary) -> Option<u8> {
    if summary.status == TransferStatus::Succeeded {
        return Some(100);
    }
    let total = summary.total_bytes.filter(|total| *total > 0)?;
    let percent = (u128::from(summary.bytes_transferred) * 100 / u128::from(total)).min(99);
    Some(percent as u8)
}

/// Combine the descriptions of directions, states, and stages. Eliminate redundant descriptions
/// (e.g., “Transferring data…” or “Submitting target files…”). Instead, use more distinct
/// descriptions for each stage, such as “Verification phase”, “Source file validation”, or
/// “Pre-transfer preparation”.
///
/// @author kongweiguang
fn transfer_status_phase_label(
    direction: &str,
    summary: &TransferSummary,
    drag_staging: bool,
    commit_unknown: bool,
) -> String {
    let result_status = if commit_unknown {
        locale::text(
            "提交结果未知，请手动核对目标",
            "Commit result unknown; inspect the destination manually",
        )
        .to_string()
    } else if is_paused(summary) {
        locale::text("已暂停", "Paused").to_string()
    } else if drag_staging && summary.status == TransferStatus::Succeeded {
        locale::text("已就绪", "Ready").to_string()
    } else {
        transfer_status(summary.status).to_string()
    };
    let base = format!("{direction} · {result_status}");
    let distinct_phase = (!commit_unknown && !is_terminal(summary.status))
        .then_some(summary.phase)
        .flatten()
        .filter(|phase| {
            !matches!(
                (summary.status, phase),
                (TransferStatus::Transferring, TransferPhase::Transferring)
                    | (TransferStatus::Committing, TransferPhase::Committing)
            )
        });
    let status = match distinct_phase {
        Some(phase) => format!(
            "{base} · {}",
            transfer_phase_label(phase, summary.bytes_transferred)
        ),
        None => base,
    };
    if summary.cleanup_pending
        && !matches!(
            summary.status,
            TransferStatus::Failed | TransferStatus::Cancelled
        )
    {
        format!(
            "{} · {}",
            status,
            locale::text("资源清理待处理", "resource cleanup pending")
        )
    } else {
        status
    }
}

/// When a confirmation prefix is provided, it’s necessary to clearly distinguish between the verification of the breakpoint after resending the message and the verification of the original source file for the first time.
///
/// @author kongweiguang
fn transfer_phase_label(phase: TransferPhase, confirmed_bytes: u64) -> String {
    locale::text(
        match phase {
            TransferPhase::Preparing => "准备传输",
            TransferPhase::Transferring => "传输数据",
            TransferPhase::Verifying if confirmed_bytes > 0 => "核对续传断点",
            TransferPhase::Verifying => "校验源文件",
            TransferPhase::Committing => "提交目标文件",
        },
        match phase {
            TransferPhase::Preparing => "Preparing transfer",
            TransferPhase::Transferring => "Transferring data",
            TransferPhase::Verifying if confirmed_bytes > 0 => "Checking resume checkpoint",
            TransferPhase::Verifying => "Verifying source file",
            TransferPhase::Committing => "Committing destination",
        },
    )
    .to_string()
}

#[cfg(test)]
#[path = "../../../../tests/unit/files_transfer_history_projection.rs"]
mod tests;
