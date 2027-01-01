//! FilesPane 生命周期回归测试共用的无 IO 服务与窗口 fixture。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use gpui_kit::{AppContext as _, Context, Entity, TestAppContext, VisualTestContext};
use kerminal_application::{
    AppError, AppResult, ApplicationTaskExecutor,
    files::{FileAccessProvider, FileBookmarkRepository, FileService},
    transfers::{
        TransferBackend, TransferExecutionContext, TransferExecutionError, TransferQueueOptions,
        TransferService,
    },
};
use kerminal_domain::files::{
    BookmarkTarget, DeleteTargetKind, DirectoryListing, FileBookmark, FileEndpoint, FileEntry,
    FileEntryKind, FilePreview, TextDocument, WriteTextRequest, WriteTextResult,
};
use tokio::runtime::{Builder, Runtime};
use tokio_util::sync::CancellationToken;

use crate::features::files::{FilePaneSide, FileTargetNameLookup, FilesPane};

impl FilesPane {
    /// 测试辅助：触发生产视图模式切换（含发出 ViewModeChanged 事件），供 Root 集成回归使用。
    ///
    /// @author kongweiguang
    pub(crate) fn toggle_tree_view_for_test(&mut self, cx: &mut Context<Self>) {
        self.toggle_tree_view(cx);
    }

    /// 测试辅助：为紧凑右栏树视图种入根与展开子目录，不绕过生产目录状态机。
    ///
    /// @author kongweiguang
    pub(crate) fn seed_expanded_tree_subdirectory_for_test(
        &mut self,
        root: FileEndpoint,
        root_entries: Vec<FileEntry>,
        subdir: FileEndpoint,
        subdir_entries: Vec<FileEntry>,
    ) {
        let generation = self.panels[1].generation;
        self.panels[1].tree.rebind_generation(generation);
        self.panels[1]
            .tree
            .set_root_listing(root, generation, root_entries, true);
        let (request_id, _) = self.panels[1]
            .tree
            .begin_directory_request(&subdir, generation)
            .expect("test subdir request");
        assert!(self.panels[1].tree.complete_directory_request(
            &subdir,
            generation,
            request_id,
            true,
            Ok(DirectoryListing {
                directory: subdir.clone(),
                entries: subdir_entries,
            }),
        ));
        self.panels[1].tree.expand(&subdir);
    }

    /// 测试辅助：按生产入口在当前面板打开文件项，用于验证树视图打开文件后的事件链路。
    ///
    /// @author kongweiguang
    pub(crate) fn open_entry_for_test(
        &mut self,
        side: usize,
        entry: FileEntry,
        cx: &mut Context<Self>,
    ) {
        self.open_entry(side, entry, cx);
    }

    /// 测试辅助：读取紧凑右栏当前可见树节点端点，用于验证交接后的树展开与选区状态。
    ///
    /// @author kongweiguang
    pub(crate) fn tree_visible_endpoints_for_test(&self) -> Vec<FileEndpoint> {
        self.panels[1]
            .tree
            .visible_endpoints(self.show_hidden_files)
    }
}

/// 仅记录文件写操作，确认取消路径没有越过 UI 边界提交任何变更。
#[derive(Default)]
pub(crate) struct MutationCalls {
    pub(crate) list_directory: AtomicUsize,
    pub(crate) create_directory: AtomicUsize,
    pub(crate) rename: AtomicUsize,
    pub(crate) chmod: AtomicUsize,
    pub(crate) delete: AtomicUsize,
    pub(crate) directory_listing: Mutex<Option<DirectoryListing>>,
}

/// 状态型 FilesPane 测试共用独立 runtime 和拒绝 IO 的 application ports。
pub(crate) struct FilesPaneFixture {
    pub(crate) runtime: Runtime,
    pub(crate) pane: Entity<FilesPane>,
    pub(crate) mutations: Arc<MutationCalls>,
}

/// 创建未启动后台 IO 的 FilesPane entity，显式来源种子让测试不依赖被删除的隐式上下文。
///
/// @author kongweiguang
pub(crate) fn entity_fixture(
    app: &mut TestAppContext,
    endpoint: FileEndpoint,
    seed: impl FnOnce(&mut FilesPane) + 'static,
) -> FilesPaneFixture {
    app.update(gpui_kit::init);
    let (runtime, files, transfers, executor, mutations) = services();
    let pane = app.update(|cx| {
        cx.new(|_| {
            let mut pane = FilesPane::new(
                files,
                transfers,
                executor,
                FileTargetNameLookup::default(),
                endpoint,
            );
            pane.initialized = true;
            pane.transfer_query_scope =
                kerminal_application::transfers::TransferQueryScope::origins(
                    pane.transfer_origin.clone(),
                );
            seed(&mut pane);
            seed_compact_context(&mut pane);
            pane
        })
    });
    FilesPaneFixture {
        runtime,
        pane,
        mutations,
    }
}

/// 创建带真实 GPUI 窗口的 FilesPane，显式来源与列表焦点一起保留以验证生产事件路由。
///
/// @author kongweiguang
pub(crate) fn window_fixture(
    app: &mut TestAppContext,
    endpoint: FileEndpoint,
    seed: impl FnOnce(&mut FilesPane) + 'static,
) -> (
    Runtime,
    Entity<FilesPane>,
    Arc<MutationCalls>,
    &mut VisualTestContext,
) {
    app.update(gpui_kit::init);
    let (runtime, files, transfers, executor, mutations) = services();
    let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
    let mounted_pane = mounted.clone();
    let files_for_view = files.clone();
    let transfers_for_view = transfers.clone();
    let executor_for_view = executor.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let pane = cx.new(|_| {
            let mut pane = FilesPane::new(
                files_for_view,
                transfers_for_view,
                executor_for_view,
                FileTargetNameLookup::default(),
                endpoint,
            );
            pane.initialized = true;
            pane.transfer_query_scope =
                kerminal_application::transfers::TransferQueryScope::origins(
                    pane.transfer_origin.clone(),
                );
            seed(&mut pane);
            seed_compact_context(&mut pane);
            pane
        });
        *mounted_pane.borrow_mut() = Some(pane.clone());
        gpui_kit::base::Root::new(pane, window, cx)
    });
    let pane = mounted
        .borrow_mut()
        .take()
        .expect("FilesPane window fixture mounted");
    draw(visual);
    (runtime, pane, mutations, visual)
}

/// 旧 fixture 的端点种子显式标明来源，避免测试继续依赖生产已删除的无 binding 推断。
///
/// @author kongweiguang
pub(crate) fn seed_compact_context(pane: &mut FilesPane) {
    if pane.current_terminal_endpoint.is_some() {
        pane.compact_context = pane
            .current_terminal_binding
            .clone()
            .map(super::CompactFilesContext::Terminal)
            .unwrap_or_else(|| {
                super::CompactFilesContext::FileWorkspace(kerminal_domain::identity::TabId::new())
            });
    }
}

/// 绘制两帧以完成文件列表焦点与测试辅助节点注册。
pub(crate) fn draw(visual: &mut VisualTestContext) {
    visual.run_until_parked();
    for _ in 0..2 {
        visual.update(|window, app| window.draw(app).clear(app));
    }
}

/// 构造完整远端 endpoint，确保 fixture 不依赖宿主本地路径语法。
pub(crate) fn remote_endpoint(
    host: &kerminal_domain::identity::HostId,
    path: &str,
) -> FileEndpoint {
    FileEndpoint::remote(host.clone(), path).expect("valid test endpoint")
}

/// 按 parent endpoint 构造稳定的测试行，保留树和列表一致的真实路径身份。
pub(crate) fn remote_entry(parent: &FileEndpoint, name: &str, kind: FileEntryKind) -> FileEntry {
    let FileEndpoint::Remote { host_id, path } = parent else {
        panic!("test directory must be remote");
    };
    FileEntry {
        endpoint: FileEndpoint::Remote {
            host_id: host_id.clone(),
            path: path.join_name(name).expect("valid test item name"),
        },
        name: name.to_owned(),
        kind,
        size: None,
        modified: None,
        permissions: None,
        is_hidden: name.starts_with('.'),
        raw: None,
    }
}

/// 安装与指定代次匹配的目录快照，使失效测试能分离比较对象与结果。
pub(crate) fn seed_listing(
    pane: &mut FilesPane,
    side: usize,
    generation: u64,
    entries: Vec<FileEntry>,
) {
    let directory = pane.panels[side].endpoint.clone();
    pane.panels[side].generation = generation;
    pane.panels[side].loading = false;
    pane.panels[side].set_listing(Some(DirectoryListing { directory, entries }));
}

/// 为 Root 的真实抽屉绘制提供已加载目标，避免异步文件服务和真实磁盘干扰焦点回归。
///
/// @author kongweiguang
pub(crate) fn seed_compact_listing(
    pane: &mut FilesPane,
    endpoint: FileEndpoint,
    entries: Vec<FileEntry>,
) {
    pane.initialized = true;
    pane.current_terminal_endpoint = Some(endpoint.clone());
    seed_compact_context(pane);
    pane.panels[1].endpoint = endpoint;
    pane.panels[1].requested_endpoint = None;
    seed_listing(pane, 1, 1, entries);
}

/// 绘制边界测试使用严格隔离 runtime 和不执行传输/文件 IO 的 ports。
pub(crate) fn services() -> (
    Runtime,
    FileService,
    TransferService,
    ApplicationTaskExecutor,
    Arc<MutationCalls>,
) {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime can be created");
    let mutations = Arc::new(MutationCalls::default());
    let files = FileService::new(
        vec![Arc::new(StateOnlyFileProvider {
            mutations: mutations.clone(),
        })],
        Arc::new(EmptyBookmarks),
    )
    .expect("test file provider is registered");
    let transfers = TransferService::new(
        vec![Arc::new(DisabledTransferBackend)],
        runtime.handle().clone(),
        TransferQueueOptions::default(),
    )
    .expect("test transfer backend is registered");
    let executor = ApplicationTaskExecutor::new(runtime.handle().clone());
    (runtime, files, transfers, executor, mutations)
}

/// 通过生产请求入口驱动 Root 回归，避免测试直接伪造面板的目标与代次状态。
///
/// @author kongweiguang
pub(crate) fn request_saved_host(
    pane: &mut FilesPane,
    side: FilePaneSide,
    host_id: kerminal_domain::identity::HostId,
    cx: &mut Context<FilesPane>,
) {
    pane.request_sftp_host(side, host_id, cx);
}

/// 按已通过预检的生产入口切换目标，使持久化回归同时验证真实面板状态和事件。
///
/// @author kongweiguang
pub(crate) fn bind_host_target(
    pane: &mut FilesPane,
    side: FilePaneSide,
    endpoint: FileEndpoint,
    cx: &mut Context<FilesPane>,
) {
    pane.bind_selected_endpoint(side, endpoint, cx);
}

/// 使用当前活动身份关闭主机标签，不伪造右侧未选择的文件面板状态。
///
/// @author kongweiguang
pub(crate) fn close_active_host_tab(
    pane: &mut FilesPane,
    side: FilePaneSide,
    cx: &mut Context<FilesPane>,
) {
    if let Some(id) = pane.host_picker.host_tabs.active[side.index()] {
        pane.close_host_tab(side, id, cx);
    }
}

/// 读取真实面板端点，以确认迟到回执不会改写随后替换的标签。
///
/// @author kongweiguang
pub(crate) fn panel_endpoint(pane: &FilesPane, side: FilePaneSide) -> FileEndpoint {
    pane.panels[side.index()].endpoint.clone()
}

/// 模拟已卸载文件面板的迟到导航事件，仍经生产租约与 Root 订阅门禁。
///
/// @author kongweiguang
pub(crate) fn request_fixture_open(
    pane: &mut FilesPane,
    endpoint: FileEndpoint,
    cx: &mut Context<FilesPane>,
) {
    pane.request_open_file(endpoint, cx);
}

/// Root 关闭回归只控制受理屏障，避免依赖真实文件系统或传输后端时序。
///
/// @author kongweiguang
pub(crate) fn begin_enqueue_barrier(pane: &mut FilesPane, cx: &mut Context<FilesPane>) {
    pane.begin_transfer_preparation([true, true], cx)
        .expect("test enqueue preparation");
    pane.transfer_submission.as_mut().expect("submission").phase =
        super::TransferSubmissionPhase::Enqueuing;
}

/// 模拟真实入队回执释放屏障，关闭测试可再次执行原来的用户操作。
///
/// @author kongweiguang
pub(crate) fn finish_enqueue_barrier(pane: &mut FilesPane) {
    pane.end_transfer_submission();
}

/// 不支持任何真实传输，防止 UI 生命周期测试误触队列执行。
struct DisabledTransferBackend;

#[async_trait]
impl TransferBackend for DisabledTransferBackend {
    /// 测试不入队传输任务，后端声明没有可执行请求。
    fn supports(&self, _: &kerminal_domain::files::TransferRequest) -> bool {
        false
    }

    /// 任何意外调用都失败关闭，测试应先在可观察 UI 状态中发现它。
    async fn execute(
        &self,
        _: TransferExecutionContext,
    ) -> Result<kerminal_application::transfers::TransferExecutionResult, TransferExecutionError>
    {
        panic!("state-only FilesPane fixture must not execute transfers")
    }
}

/// 文件 provider 仅允许构造 pane；预览、目录和写操作都不访问实际文件系统。
struct StateOnlyFileProvider {
    mutations: Arc<MutationCalls>,
}

#[async_trait]
impl FileAccessProvider for StateOnlyFileProvider {
    /// 接受所有目标以保持 FilesPane 初始化可验证，所有 IO 方法都显式拒绝执行。
    fn supports(&self, _: &FileEndpoint) -> bool {
        true
    }

    /// 默认拒绝读取；计数和显式内存 listing 允许验证真实目录回读次数，不执行实际 IO。
    ///
    /// @author kongweiguang
    async fn list_directory(
        &self,
        _: CancellationToken,
        endpoint: FileEndpoint,
    ) -> AppResult<DirectoryListing> {
        self.mutations.list_directory.fetch_add(1, Ordering::AcqRel);
        if let Some(listing) = self
            .mutations
            .directory_listing
            .lock()
            .expect("in-memory listing mutex")
            .as_ref()
            .filter(|listing| listing.directory == endpoint)
            .cloned()
        {
            return Ok(listing);
        }
        Err(AppError::unsupported("state-only test provider"))
    }

    /// 测试不读取预览数据，防止服务边界外的 IO 影响结果。
    async fn preview_file(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: usize,
    ) -> AppResult<FilePreview> {
        Err(AppError::unsupported("state-only test provider"))
    }

    /// 测试不打开可编辑文本文件。
    async fn read_text_file(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: usize,
    ) -> AppResult<TextDocument> {
        Err(AppError::unsupported("state-only test provider"))
    }

    /// 测试不提交文本写入。
    async fn write_text_file(
        &self,
        _: CancellationToken,
        _: WriteTextRequest,
    ) -> AppResult<WriteTextResult> {
        Err(AppError::unsupported("state-only test provider"))
    }

    /// 记录目录创建提交，取消回归会断言计数仍为零。
    async fn create_directory(&self, _: CancellationToken, _: FileEndpoint) -> AppResult<()> {
        self.mutations
            .create_directory
            .fetch_add(1, Ordering::AcqRel);
        Err(AppError::unsupported("state-only test provider"))
    }

    /// 记录重命名提交，取消回归会断言计数仍为零。
    async fn rename(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: FileEndpoint,
    ) -> AppResult<()> {
        self.mutations.rename.fetch_add(1, Ordering::AcqRel);
        Err(AppError::unsupported("state-only test provider"))
    }

    /// 记录权限提交，取消回归会断言计数仍为零。
    async fn chmod(&self, _: CancellationToken, _: FileEndpoint, _: u32) -> AppResult<()> {
        self.mutations.chmod.fetch_add(1, Ordering::AcqRel);
        Err(AppError::unsupported("state-only test provider"))
    }

    /// 记录删除提交，取消回归会断言计数仍为零。
    async fn delete(
        &self,
        _: CancellationToken,
        _: FileEndpoint,
        _: DeleteTargetKind,
    ) -> AppResult<()> {
        self.mutations.delete.fetch_add(1, Ordering::AcqRel);
        Err(AppError::unsupported("state-only test provider"))
    }
}

/// FilesPane 生命周期测试不使用书签，repository 仍需满足 FileService 装配约束。
struct EmptyBookmarks;

#[async_trait]
impl FileBookmarkRepository for EmptyBookmarks {
    /// 返回空集合，不读取用户数据目录。
    async fn list(&self, _: CancellationToken, _: BookmarkTarget) -> AppResult<Vec<FileBookmark>> {
        Ok(Vec::new())
    }

    /// 测试不写入书签。
    async fn set(
        &self,
        _: CancellationToken,
        _: FileBookmark,
        _: bool,
    ) -> AppResult<Vec<FileBookmark>> {
        Err(AppError::unsupported("state-only test bookmarks"))
    }
}
