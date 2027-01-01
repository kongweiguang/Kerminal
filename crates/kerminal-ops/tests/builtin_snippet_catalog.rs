//! Freeze the resources of the built-in directory and the contract for user/built-in segments.
//!
//! @author kongweiguang

use std::{fs, path::PathBuf};

use kerminal_application::commands::SnippetRepository;
use kerminal_domain::commands::{
    SnippetCatalogListRequest, SnippetCatalogOrigin, SnippetDefaultAction, SnippetDefinition,
    SnippetRisk, SnippetScope,
};
use kerminal_ops::commands::FileCommandCatalogRepository;
use kerminal_storage::storage::StorageCoordinator;

struct TemporaryConfigRoot(PathBuf);

impl TemporaryConfigRoot {
    /// Each integration test uses a isolated `.kerminal` root, to avoid reading or modifying actual user configurations.
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "kerminal-builtin-snippets-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).expect("创建隔离配置目录");
        Self(root)
    }

    /// Created an adapter for real file segments, and verified the consistent query behavior of embedded directories and user-defined TOML structures.
    fn repository(&self) -> FileCommandCatalogRepository {
        FileCommandCatalogRepository::new(StorageCoordinator::new(self.0.clone()), true)
    }
}

impl Drop for TemporaryConfigRoot {
    /// After the test is completed, only the temporary root directory created during this test should be cleaned up.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Frozen resources must completely reflect the stable IDs from the old v2 version, along with the read-only metadata.
#[tokio::test]
async fn frozen_v2_resources_project_complete_catalog_metadata() {
    let repository = TemporaryConfigRoot::new().repository();
    let catalog = repository
        .list(SnippetCatalogListRequest {
            origin: Some(SnippetCatalogOrigin::Builtin),
            limit: Some(500),
            ..SnippetCatalogListRequest::default()
        })
        .await
        .expect("解析冻结的内置片段资源");
    assert_eq!(catalog.len(), 39);

    let mut ids = catalog
        .iter()
        .map(|item| item.id.as_str())
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 39, "内置 ID 必须唯一");
    assert!(catalog.iter().all(|item| {
        item.origin == SnippetCatalogOrigin::Builtin
            && item.command_spec.is_some()
            && item.owner.is_some()
            && item.tested_version.is_some()
            && item.catalog_version.is_some()
            && item.source_name.is_some()
            && item.source_url.is_some()
    }));
}

/// The unified directory is filtered based on source and scope. Any segments continue to match Local/SSH requests.
#[tokio::test]
async fn list_merges_builtin_and_user_catalog_with_legacy_filters() {
    let temporary = TemporaryConfigRoot::new();
    let repository = temporary.repository();
    repository
        .save_user(user_definition())
        .await
        .expect("创建临时用户片段");

    let all = repository
        .list(SnippetCatalogListRequest {
            limit: Some(500),
            ..SnippetCatalogListRequest::default()
        })
        .await
        .expect("读取统一目录");
    assert_eq!(all.len(), 40);
    assert_eq!(
        all.iter()
            .filter(|item| item.origin == SnippetCatalogOrigin::Builtin)
            .count(),
        39
    );
    assert_eq!(
        all.iter()
            .find(|item| item.id == "snippet.user.catalog-test")
            .map(|item| item.pack.as_str()),
        Some("mine")
    );

    let builtin_only = repository
        .list(SnippetCatalogListRequest {
            origin: Some(SnippetCatalogOrigin::Builtin),
            limit: Some(500),
            ..SnippetCatalogListRequest::default()
        })
        .await
        .expect("按来源筛选内置目录");
    assert_eq!(builtin_only.len(), 39);
    assert!(
        builtin_only
            .iter()
            .all(|item| item.origin == SnippetCatalogOrigin::Builtin)
    );

    let local = repository
        .list(SnippetCatalogListRequest {
            scope: Some(SnippetScope::Local),
            limit: Some(500),
            ..SnippetCatalogListRequest::default()
        })
        .await
        .expect("按本地范围筛选目录");
    assert!(
        local.iter().any(|item| {
            item.id == "snippet.user.catalog-test" && item.scope == SnippetScope::Any
        })
    );

    let any_scope = repository
        .list(SnippetCatalogListRequest {
            scope: Some(SnippetScope::Any),
            limit: Some(500),
            ..SnippetCatalogListRequest::default()
        })
        .await
        .expect("按通用范围筛选目录");
    assert!(any_scope.iter().all(|item| item.scope == SnippetScope::Any));
}

/// For precise queries, select directories based on composite identities. User files and built-in resources can have the same ID without causing any backtracking between them.
#[tokio::test]
async fn exact_lookup_keeps_origin_identity_when_ids_collide() {
    let temporary = TemporaryConfigRoot::new();
    let repository = temporary.repository();
    let builtin = repository
        .list(SnippetCatalogListRequest {
            origin: Some(SnippetCatalogOrigin::Builtin),
            limit: None,
            ..SnippetCatalogListRequest::default()
        })
        .await
        .expect("读取内置目录")
        .into_iter()
        .next()
        .expect("内置目录非空");
    let mut user = user_definition();
    user.id = builtin.id.clone();
    user.title = "same ID user entry".to_owned();
    repository
        .save_user(user)
        .await
        .expect("创建与内置项同 ID 的用户定义");

    let user_item = repository
        .get_catalog_item(SnippetCatalogOrigin::User, builtin.id.clone())
        .await
        .expect("精确读取用户来源")
        .expect("用户来源存在");
    let builtin_item = repository
        .get_catalog_item(SnippetCatalogOrigin::Builtin, builtin.id.clone())
        .await
        .expect("精确读取内置来源")
        .expect("内置来源存在");

    assert_eq!(user_item.origin, SnippetCatalogOrigin::User);
    assert_eq!(user_item.title, "same ID user entry");
    assert_eq!(builtin_item.origin, SnippetCatalogOrigin::Builtin);
    assert_eq!(builtin_item.title, builtin.title);
    assert!(
        repository
            .get_catalog_item(
                SnippetCatalogOrigin::Builtin,
                "missing-user-only".to_owned()
            )
            .await
            .expect("读取不存在的内置项")
            .is_none()
    );
}

/// Use simple and effective definitions to verify the user directory. Avoid introducing any state dependencies that go beyond what is necessary for testing purposes.
fn user_definition() -> SnippetDefinition {
    SnippetDefinition {
        id: "snippet.user.catalog-test".to_owned(),
        title: "Catalog test".to_owned(),
        command: "printf ok".to_owned(),
        description: Some("isolated catalog fixture".to_owned()),
        tags: vec!["fixture".to_owned()],
        sort_order: 0,
        scope: SnippetScope::Any,
        category: Some("test".to_owned()),
        risk: SnippetRisk::Inspect,
        default_action: SnippetDefaultAction::Insert,
        variables: Vec::new(),
        context_bindings: Vec::new(),
        derived_from: None,
    }
}
