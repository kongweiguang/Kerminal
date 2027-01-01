//! The JSON v1 batch import file storage end-to-end read-back contract.
//!
//! @author kongweiguang

use std::{collections::BTreeSet, fs, path::PathBuf};

use kerminal_application::commands::{
    MAX_SNIPPET_TRANSFER_ITEMS, SnippetImportBatchRequest, SnippetImportBatchState,
    SnippetRepository,
};
use kerminal_domain::commands::{
    SnippetCatalogListRequest, SnippetCatalogOrigin, SnippetDefaultAction, SnippetDefinition,
    SnippetRisk, SnippetScope,
};
use kerminal_ops::commands::FileCommandCatalogRepository;
use kerminal_storage::storage::StorageCoordinator;
use uuid::Uuid;

struct TemporaryConfigRoot(PathBuf);

impl TemporaryConfigRoot {
    /// Each batch import operation uses a separate data root; therefore, the user’s Kerminal configuration is not read from or modified.
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("snippet-import-roundtrip-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).expect("创建隔离配置目录");
        Self(root)
    }

    /// By creating a real adapter based on the production file storage structure, it’s possible to avoid using mock implementations for verifying disk format compliance.
    fn repository(&self) -> FileCommandCatalogRepository {
        FileCommandCatalogRepository::new(StorageCoordinator::new(self.0.clone()), true)
    }
}

impl Drop for TemporaryConfigRoot {
    /// Only the root directory of the current use case is cleaned up, without affecting the status of other applications.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A single atomic batch can fully save and read-back 501 items. Directory queries will no longer be limited by the previous 500 limit.
#[tokio::test]
async fn five_hundred_one_snippets_round_trip_as_one_batch() {
    let temporary = TemporaryConfigRoot::new();
    let repository = temporary.repository();
    let definitions = (0..501).map(snippet_definition).collect::<Vec<_>>();
    let expected_ids = definitions
        .iter()
        .map(|definition| definition.id.clone())
        .collect::<BTreeSet<_>>();
    let request = SnippetImportBatchRequest {
        batch_id: "batch-501-roundtrip".to_owned(),
        definitions,
    };

    let committed = repository
        .commit_import_batch(request.clone())
        .await
        .expect("提交完整 501 项事务");
    let SnippetImportBatchState::Committed(receipt) = committed.clone() else {
        panic!("完整批次必须得到确定提交回执");
    };
    assert_eq!(receipt.batch_id, request.batch_id);
    assert_eq!(receipt.imported_ids.len(), 501);
    assert_eq!(
        receipt
            .imported_ids
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>(),
        expected_ids
    );

    assert_eq!(
        repository
            .commit_import_batch(request.clone())
            .await
            .expect("同批次相同内容应幂等回读"),
        committed
    );
    assert_eq!(
        repository
            .import_batch_status(request.batch_id)
            .await
            .expect("读取持久化回执"),
        committed
    );

    let all = repository
        .list(SnippetCatalogListRequest {
            origin: Some(SnippetCatalogOrigin::User),
            limit: None,
            ..SnippetCatalogListRequest::default()
        })
        .await
        .expect("读取完整用户目录");
    assert_eq!(all.len(), 501);
    assert_eq!(
        all.iter()
            .map(|item| item.id.clone())
            .collect::<BTreeSet<_>>(),
        expected_ids
    );
    let requested_limit = repository
        .list(SnippetCatalogListRequest {
            origin: Some(SnippetCatalogOrigin::User),
            limit: Some(MAX_SNIPPET_TRANSFER_ITEMS),
            ..SnippetCatalogListRequest::default()
        })
        .await
        .expect("读取允许的传输上限");
    assert_eq!(requested_limit.len(), 501);

    let last = repository
        .get_user("imported-0500".to_owned())
        .await
        .expect("读取末项定义")
        .expect("末项仍在磁盘");
    assert_eq!(last.title, "Fixture 500");
    assert_eq!(last.command, "printf 'fixture-500'");
    assert_eq!(last.sort_order, 500);
}

/// Construct valid command definitions without sensitive default values. Ensure that each imported file has a unique identity.
fn snippet_definition(index: usize) -> SnippetDefinition {
    SnippetDefinition {
        id: format!("imported-{index:04}"),
        title: format!("Fixture {index}"),
        command: format!("printf 'fixture-{index}'"),
        description: Some("bounded integration fixture".to_owned()),
        tags: vec!["fixture".to_owned()],
        sort_order: index as i64,
        scope: SnippetScope::Any,
        category: Some("roundtrip".to_owned()),
        risk: SnippetRisk::Inspect,
        default_action: SnippetDefaultAction::Insert,
        variables: Vec::new(),
        context_bindings: Vec::new(),
        derived_from: None,
    }
}
