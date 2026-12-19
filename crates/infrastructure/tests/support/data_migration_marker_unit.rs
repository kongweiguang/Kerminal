//! 当前格式只接受契约 4；契约 1、2、3 只能通过显式迁移，未知代不猜测。
//!
//! @author kongweiguang

use super::*;

/// 精确列举支持边界，防止用小于当前版本的宽泛判断放行未知旧契约。
/// @author kongweiguang
#[test]
fn only_known_previous_contracts_are_migratable() {
    assert_eq!(
        classify_marker_bytes(&current_marker_bytes()).expect("当前 marker 可分类"),
        MarkerRead::Current
    );
    assert_eq!(
        classify_marker_bytes(&previous_marker_bytes()).expect("旧 marker 可分类"),
        MarkerRead::PreviousSupported(2)
    );
    assert_eq!(
        classify_marker_bytes(&earliest_marker_bytes()).expect("最早已发布 marker 可分类"),
        MarkerRead::PreviousSupported(1)
    );
    assert_eq!(
        classify_marker_bytes(&file_tabs_marker_bytes()).expect("旧文件标签契约可分类"),
        MarkerRead::PreviousSupported(3)
    );
    assert_eq!(
        classify_marker_bytes(&legacy_git_sync_marker_bytes()).expect("旧 Git 同步契约可分类"),
        MarkerRead::PreviousSupported(4)
    );
    for (format, contract, expected) in [
        (
            4,
            0,
            DataMigrationBlocker::UnsupportedMigrationContract {
                migration_contract: 0,
            },
        ),
        (
            4,
            6,
            DataMigrationBlocker::FutureMigrationContract {
                migration_contract: 6,
            },
        ),
        (
            3,
            1,
            DataMigrationBlocker::UnsupportedDataFormat { data_format: 3 },
        ),
        (
            5,
            1,
            DataMigrationBlocker::FutureDataFormat { data_format: 5 },
        ),
    ] {
        let bytes = format!("data_format = {format}\nmigration_contract = {contract}\n");
        assert_eq!(
            classify_marker_bytes(bytes.as_bytes()).expect("已知字段可分类"),
            MarkerRead::Blocked(expected)
        );
    }
}

/// 未来格式/契约即使带新增字段也必须优先识别，不能被 deny_unknown_fields 误报损坏。
#[test]
fn future_marker_version_is_detected_before_unknown_field_validation() {
    let future_format = b"data_format = 9\nmigration_contract = 5\nfuture_field = true\n";
    let details = classify_marker_bytes_detailed(future_format).expect("未来格式可分类");
    assert_eq!(
        details.state,
        MarkerRead::Blocked(DataMigrationBlocker::FutureDataFormat { data_format: 9 })
    );
    assert_eq!(details.fields.data_format, Some(9));
    assert_eq!(details.fields.migration_contract, Some(5));

    let future_contract = b"data_format = 4\r\nmigration_contract = 6\r\nnew_field = 1\r\n";
    let details = classify_marker_bytes_detailed(future_contract).expect("未来契约可分类");
    assert_eq!(
        details.state,
        MarkerRead::Blocked(DataMigrationBlocker::FutureMigrationContract {
            migration_contract: 6
        })
    );
    assert_eq!(details.fields.data_format, Some(4));
    assert_eq!(details.fields.migration_contract, Some(6));

    let crlf_previous = b"migration_contract = 4\r\ndata_format = 4\r\n# comment\r\n";
    assert_eq!(
        classify_marker_bytes(crlf_previous).expect("CRLF 旧契约可分类"),
        MarkerRead::PreviousSupported(4)
    );
}

/// 旧 marker 可以保留注释和换行供 CAS 备份，但未来字段不因版本号已知而被忽略。
#[test]
fn previous_marker_preserves_semantic_scope_without_accepting_unknown_fields() {
    let source = b"# previous candidate\r\nmigration_contract = 1\r\ndata_format = 4\r\n";
    assert_eq!(
        classify_marker_bytes(source).expect("旧 marker 原文可分类"),
        MarkerRead::PreviousSupported(1)
    );
    assert_eq!(
        classify_marker_bytes(b"data_format = 4\nmigration_contract = 1\nfuture = true\n")
            .expect("未来字段可分类"),
        MarkerRead::Blocked(DataMigrationBlocker::MarkerCorrupt),
    );
}

/// 超出 u32 的未来版本号先比较再饱和，不能因 narrowing 失败而被误报损坏。
#[test]
fn future_marker_above_u32_is_saturated_not_corrupt() {
    let source = format!(
        "data_format = {}\nmigration_contract = 5\n",
        u64::from(u32::MAX) + 1
    );
    let details = classify_marker_bytes_detailed(source.as_bytes()).expect("超大版本可分类");
    assert_eq!(
        details.state,
        MarkerRead::Blocked(DataMigrationBlocker::FutureDataFormat {
            data_format: u32::MAX
        })
    );
    assert_eq!(details.fields.data_format, Some(u32::MAX));
    assert!(!details.protected_unclassifiable);
}

/// 超过 4 KiB 的 marker 文件只做有界探测，标记为受保护不可分类且保留完整字段诊断。
#[test]
fn oversized_marker_file_is_protected_unclassifiable() {
    let root = tempfile::tempdir().expect("临时根可创建");
    let mut source = b"data_format = 5\nmigration_contract = 5\n".to_vec();
    source.extend_from_slice(&vec![b'#'; 5000]);
    source.push(b'\n');
    std::fs::write(root.path().join(MARKER_FILE_NAME), &source).unwrap();
    let details = read_marker_detailed(root.path()).expect("超大 marker 可读取诊断");
    let direct = classify_marker_bytes_detailed(&source).expect("字节入口同样执行大小门禁");
    assert!(direct.protected_unclassifiable);
    assert!(details.protected_unclassifiable);
    assert_eq!(details.fields.data_format, Some(5));
    assert_eq!(details.fields.migration_contract, Some(5));
    assert_eq!(
        details.state,
        MarkerRead::Blocked(DataMigrationBlocker::MarkerCorrupt)
    );
}

/// 双引号键中的 TOML Unicode 转义必须先解码，才能识别受保护的未来字段。
#[test]
fn escaped_quoted_marker_key_is_decoded_before_future_classification() {
    let source = r#""data_\u0066ormat" = 18446744073709551616
migration_contract = 5
"#;
    let details = classify_marker_bytes_detailed(source.as_bytes()).expect("转义键可分类");
    assert_eq!(
        details.state,
        MarkerRead::Blocked(DataMigrationBlocker::FutureDataFormat {
            data_format: u32::MAX
        })
    );
    assert_eq!(details.fields.data_format, Some(u32::MAX));
    assert!(!details.protected_unclassifiable);
}

/// 原始 TOML 整数即使超过 i64/u64 也必须识别为未来代，不能退化成可自动隔离的损坏标记。
#[test]
fn raw_toml_integer_overflow_is_future_protected() {
    for source in [
        "data_format = 18446744073709551616\nmigration_contract = 5\n",
        "\"data_format\" = 18446744073709551616\nmigration_contract = 5\n",
        "'data_format' = 18446744073709551616\nmigration_contract = 5\n",
        "data_format = 340282366920938463463374607431768211456\nmigration_contract = 5\n",
    ] {
        let details = classify_marker_bytes_detailed(source.as_bytes()).expect("溢出版本可分类");
        assert_eq!(
            details.state,
            MarkerRead::Blocked(DataMigrationBlocker::FutureDataFormat {
                data_format: u32::MAX
            }),
            "{source}"
        );
        assert_eq!(details.fields.data_format, Some(u32::MAX));
        assert!(!details.protected_unclassifiable);
    }

    let contract = "'migration_contract' = 18446744073709551616\ndata_format = 4\n";
    let details = classify_marker_bytes_detailed(contract.as_bytes()).expect("溢出契约可分类");
    assert_eq!(
        details.state,
        MarkerRead::Blocked(DataMigrationBlocker::FutureMigrationContract {
            migration_contract: u32::MAX
        })
    );
    assert_eq!(details.fields.migration_contract, Some(u32::MAX));
}
