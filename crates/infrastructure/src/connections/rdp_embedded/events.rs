//! 有界会话事件及可重订阅的最新画面快照。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::rdp_session::{
        RdpCursorUpdate, RdpDirtyTile, RdpSessionEvent, RdpSessionEventStream, RdpSessionMetadata,
        RdpSessionPhase,
    },
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

const EVENT_CAPACITY: usize = 128;

/// 广播瓦片只发送代次通知，避免积压队列持有数百份整屏像素。
#[derive(Clone)]
enum Notification {
    Event(RdpSessionEvent),
    Resized { epoch: u64, event: RdpSessionEvent },
    Tiles { epoch: u64, generation: u64 },
    ClipboardImage { generation: u64 },
}

/// 最新瓦片只保留一份；订阅者按代次提取增量，落后时可重建完整画面。
pub(super) struct EventHub {
    state: Mutex<EventState>,
    sender: broadcast::Sender<Notification>,
}

struct EventState {
    phase: RdpSessionEvent,
    resolution: Option<(u16, u16, u16)>,
    epoch: u64,
    generation: u64,
    tiles: HashMap<(u16, u16), (u64, RdpDirtyTile)>,
    cursor: Option<RdpCursorUpdate>,
    metadata: Option<RdpSessionMetadata>,
    clipboard_image_generation: u64,
    clipboard_image: Option<Arc<[u8]>>,
    closed: Option<RdpSessionEvent>,
}

impl EventHub {
    /// 有界广播只传通知；最新状态在同一锁下保存，订阅时不会错过切换。
    pub(super) fn new() -> Arc<Self> {
        let (sender, _) = broadcast::channel(EVENT_CAPACITY);
        Arc::new(Self {
            state: Mutex::new(EventState {
                phase: RdpSessionEvent::PhaseChanged {
                    phase: RdpSessionPhase::ConnectingTcp,
                    detail: None,
                },
                resolution: None,
                epoch: 0,
                generation: 0,
                tiles: HashMap::new(),
                cursor: None,
                metadata: None,
                clipboard_image_generation: 0,
                clipboard_image: None,
                closed: None,
            }),
            sender,
        })
    }

    /// 更新快照后发布轻量通知；图片只保留最新一份，避免慢订阅者积压大载荷。
    pub(super) fn publish(&self, event: RdpSessionEvent) -> AppResult<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| AppError::infrastructure("RDP 事件状态不可用"))?;
        if state.closed.is_some() {
            return Err(AppError::conflict("RDP 会话已关闭"));
        }
        let notification = match &event {
            RdpSessionEvent::PhaseChanged { .. } => {
                state.phase = event.clone();
                Notification::Event(event)
            }
            RdpSessionEvent::FrameResized { .. } => apply_resize(&mut state, event)?,
            RdpSessionEvent::TilesUpdated { .. } => apply_tiles(&mut state, event)?,
            RdpSessionEvent::CursorUpdated(cursor) => {
                state.cursor = Some(cursor.clone());
                Notification::Event(event)
            }
            RdpSessionEvent::MetadataUpdated(metadata) => {
                state.metadata = Some(metadata.clone());
                Notification::Event(event)
            }
            RdpSessionEvent::Closed { .. } => {
                state.closed = Some(event.clone());
                Notification::Event(event)
            }
            RdpSessionEvent::ClipboardImageReceived(bytes) => {
                state.clipboard_image_generation = state
                    .clipboard_image_generation
                    .checked_add(1)
                    .ok_or_else(|| AppError::conflict("RDP 剪贴板图片代次耗尽"))?;
                state.clipboard_image = Some(bytes.clone());
                Notification::ClipboardImage {
                    generation: state.clipboard_image_generation,
                }
            }
            RdpSessionEvent::ClipboardTextReceived(_)
            | RdpSessionEvent::ClipboardFilesReceived { .. } => {
                state.clipboard_image = None;
                Notification::Event(event)
            }
        };
        // 没有观察者时广播失败不是协议故障；快照仍可被后续订阅读取。
        let _ = self.sender.send(notification);
        Ok(())
    }

    /// 尺寸和完整帧在同一锁域替换，订阅者不能在重置与首帧之间读到空快照。
    pub(super) fn publish_frame(
        &self,
        resize: Option<(u16, u16, u16)>,
        generation: u64,
        tiles: Vec<RdpDirtyTile>,
    ) -> AppResult<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| AppError::infrastructure("RDP 事件状态不可用"))?;
        if state.closed.is_some() {
            return Err(AppError::conflict("RDP 会话已关闭"));
        }
        if generation <= state.generation {
            return Err(AppError::conflict("RDP 瓦片代次无效"));
        }
        if resize.is_some() && state.epoch == u64::MAX {
            return Err(AppError::conflict("RDP 画面代次耗尽"));
        }
        if let Some((width, height, tile_size)) = resize {
            let notification = apply_resize(
                &mut state,
                RdpSessionEvent::FrameResized {
                    width,
                    height,
                    tile_size,
                },
            )?;
            let _ = self.sender.send(notification);
        }
        let notification = apply_tiles(
            &mut state,
            RdpSessionEvent::TilesUpdated { generation, tiles },
        )?;
        let _ = self.sender.send(notification);
        Ok(())
    }

    /// 在同一锁内取得快照和增量游标，防止订阅瞬间丢失状态变更。
    pub(super) fn subscribe(self: &Arc<Self>) -> AppResult<Box<dyn RdpSessionEventStream>> {
        let state = self
            .state
            .lock()
            .map_err(|_| AppError::infrastructure("RDP 事件状态不可用"))?;
        let receiver = self.sender.subscribe();
        let mut initial = VecDeque::new();
        initial.push_back(state.phase.clone());
        if let Some((width, height, tile_size)) = state.resolution {
            initial.push_back(RdpSessionEvent::FrameResized {
                width,
                height,
                tile_size,
            });
            if !state.tiles.is_empty() {
                let mut tiles: Vec<_> =
                    state.tiles.values().map(|(_, tile)| tile.clone()).collect();
                tiles.sort_by_key(|tile| (tile.row, tile.col));
                initial.push_back(RdpSessionEvent::TilesUpdated {
                    generation: state.generation,
                    tiles,
                });
            }
        }
        if let Some(cursor) = &state.cursor {
            initial.push_back(RdpSessionEvent::CursorUpdated(cursor.clone()));
        }
        if let Some(metadata) = &state.metadata {
            initial.push_back(RdpSessionEvent::MetadataUpdated(metadata.clone()));
        }
        if let Some(closed) = &state.closed {
            initial.push_back(closed.clone());
        }
        Ok(Box::new(EventStream {
            hub: self.clone(),
            initial,
            receiver,
            seen_generation: state.generation,
            ended: false,
        }))
    }
}

/// 尺寸通知和快照共用同一代次，避免旧尺寸通知绑定到新瓦片。
fn apply_resize(state: &mut EventState, event: RdpSessionEvent) -> AppResult<Notification> {
    let RdpSessionEvent::FrameResized {
        width,
        height,
        tile_size,
    } = &event
    else {
        return Err(AppError::invalid("RDP 尺寸事件无效"));
    };
    state.epoch = state
        .epoch
        .checked_add(1)
        .ok_or_else(|| AppError::conflict("RDP 画面代次耗尽"))?;
    state.resolution = Some((*width, *height, *tile_size));
    state.tiles.clear();
    Ok(Notification::Resized {
        epoch: state.epoch,
        event,
    })
}

/// 瓦片代次必须单调，慢订阅者只获取各位置的最新完整像素。
fn apply_tiles(state: &mut EventState, event: RdpSessionEvent) -> AppResult<Notification> {
    let RdpSessionEvent::TilesUpdated { generation, tiles } = event else {
        return Err(AppError::invalid("RDP 瓦片事件无效"));
    };
    if generation <= state.generation {
        return Err(AppError::conflict("RDP 瓦片代次无效"));
    }
    state.generation = generation;
    for tile in tiles {
        state.tiles.insert((tile.col, tile.row), (generation, tile));
    }
    Ok(Notification::Tiles {
        epoch: state.epoch,
        generation,
    })
}

struct EventStream {
    hub: Arc<EventHub>,
    initial: VecDeque<RdpSessionEvent>,
    receiver: broadcast::Receiver<Notification>,
    seen_generation: u64,
    ended: bool,
}

#[async_trait]
impl RdpSessionEventStream for EventStream {
    /// 落后或尺寸代次变化时显式失败；图片通知只交付仍然最新的载荷。
    async fn recv(&mut self, cancel: CancellationToken) -> AppResult<Option<RdpSessionEvent>> {
        loop {
            if cancel.is_cancelled() {
                return Err(AppError::cancelled("RDP 事件订阅已取消"));
            }
            if self.ended {
                return Ok(None);
            }
            let event = if let Some(event) = self.initial.pop_front() {
                event
            } else {
                let notification = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AppError::cancelled("RDP 事件订阅已取消")),
                    item = self.receiver.recv() => match item {
                        Ok(item) => item,
                        Err(broadcast::error::RecvError::Closed) => return Ok(None),
                        Err(broadcast::error::RecvError::Lagged(_)) => return Err(AppError::conflict("RDP 事件丢失，请重新订阅")),
                    },
                };
                match notification {
                    Notification::Event(event) => event,
                    Notification::ClipboardImage { generation } => {
                        let state = self
                            .hub
                            .state
                            .lock()
                            .map_err(|_| AppError::infrastructure("RDP 事件状态不可用"))?;
                        if state.clipboard_image_generation != generation {
                            continue;
                        }
                        let Some(image) = &state.clipboard_image else {
                            continue;
                        };
                        RdpSessionEvent::ClipboardImageReceived(image.clone())
                    }
                    Notification::Resized { epoch, event } => {
                        let state = self
                            .hub
                            .state
                            .lock()
                            .map_err(|_| AppError::infrastructure("RDP 事件状态不可用"))?;
                        if state.epoch != epoch {
                            return Err(AppError::conflict("RDP 画面尺寸已变化，请重新订阅"));
                        }
                        event
                    }
                    Notification::Tiles { epoch, generation } => {
                        let state = self
                            .hub
                            .state
                            .lock()
                            .map_err(|_| AppError::infrastructure("RDP 事件状态不可用"))?;
                        if state.epoch != epoch {
                            return Err(AppError::conflict("RDP 画面尺寸已变化，请重新订阅"));
                        }
                        // 较新的帧可能排在剪贴板或状态事件之后，不能借旧通知提前交付。
                        if state.generation != generation
                            || state.generation <= self.seen_generation
                        {
                            continue;
                        }
                        let mut tiles: Vec<_> = state
                            .tiles
                            .values()
                            .filter(|(generation, _)| *generation > self.seen_generation)
                            .map(|(_, tile)| tile.clone())
                            .collect();
                        tiles.sort_by_key(|tile| (tile.row, tile.col));
                        self.seen_generation = state.generation;
                        if tiles.is_empty() {
                            continue;
                        }
                        RdpSessionEvent::TilesUpdated {
                            generation: state.generation,
                            tiles,
                        }
                    }
                }
            };
            if matches!(event, RdpSessionEvent::Closed { .. }) {
                self.ended = true;
            }
            return Ok(Some(event));
        }
    }
}

/// 无法创建订阅时保留显式错误，因为应用层订阅方法本身不返回 Result。
pub(super) struct FailedEventStream(pub AppError);

#[async_trait]
impl RdpSessionEventStream for FailedEventStream {
    /// 初始化失败不可伪装成正常结束。
    async fn recv(&mut self, _cancel: CancellationToken) -> AppResult<Option<RdpSessionEvent>> {
        Err(self.0.clone())
    }
}
