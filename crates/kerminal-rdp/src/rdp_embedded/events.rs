//! Bounded session events and the latest snapshot of the re-subscribable images.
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

/// The broadcast tile only sends generation notifications, avoiding the backlog of hundreds of full-screen pixels in the queue.
#[derive(Clone)]
enum Notification {
    Event(RdpSessionEvent),
    Resized { epoch: u64, event: RdpSessionEvent },
    Tiles { epoch: u64, generation: u64 },
    ClipboardImage { generation: u64 },
}

/// Only one copy of the latest tile is retained. Subscribers can retrieve incremental updates based on their generation. In case of failure, the complete image can be restored.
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
    /// Limited broadcasting only delivers notifications; the latest status is stored within the same lock, ensuring that no switching events are missed during subscription.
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

    /// After updating the snapshot, a lightweight notification is sent. Only the latest version of the image is retained to avoid overloading slow subscribers with too many notifications.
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
        // The failure of broadcasting when there are no observers is not a protocol failure; the snapshot can still be retrieved by subsequent subscribers.
        let _ = self.sender.send(notification);
        Ok(())
    }

    /// The size and the complete frame are replaced in the same lock domain. Subscribers cannot read an empty snapshot between the reset and the first frame.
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

    /// Obtain a snapshot and an incremental cursor within the same lock, to prevent the loss of state changes during subscription.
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

/// Size notifications and snapshots share the same generation, ensuring that old size notifications are not tied to new tiles.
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

/// The generation of tiles must be monotonous. Slow subscribers only receive the latest complete pixels at each position.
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
    /// Explicit failure occurs when the generation number changes or the size changes. Image notifications are only delivered for those loads that remain up-to-date.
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
                        // Newer frames may be placed after the clipboard or status events in the queue, and thus cannot be delivered earlier than the scheduled time.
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

/// Unable to create a subscription with explicit error messages, as the application-level subscription methods do not return any results at all.
pub(super) struct FailedEventStream(pub AppError);

#[async_trait]
impl RdpSessionEventStream for FailedEventStream {
    /// Initialization failed; cannot mask this as a normal termination.
    async fn recv(&mut self, _cancel: CancellationToken) -> AppResult<Option<RdpSessionEvent>> {
        Err(self.0.clone())
    }
}
