//! 从当前可见终端文本中提取可直接操作的实体，不访问文件、网络或界面。
//!
//! @author kongweiguang

use std::collections::HashSet;
use std::ops::Range;
use std::sync::OnceLock;

use regex::Regex;

use crate::snapshot::{RenderSnapshot, TerminalPoint};

/// 按 URL、UUID、地址、路径和提交哈希区分实体，方便调用方选择后续动作。
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum QuickSelectKind {
    Url,
    Path,
    Ipv4,
    GitCommitHash,
    Uuid,
}

/// 坐标范围与终端搜索相同，起点包含、终点不包含，可跨软换行。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QuickSelectMatch {
    pub hint: String,
    pub text: String,
    pub kind: QuickSelectKind,
    pub range: Range<TerminalPoint>,
}

/// 前缀过滤同时表达精确命中和尚需输入的候选；空候选表示没有匹配。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum QuickSelectFilter {
    Exact(QuickSelectMatch),
    Candidates(Vec<QuickSelectMatch>),
}

struct SpanEntry {
    end_byte: usize,
    start: TerminalPoint,
    end: TerminalPoint,
}

struct LogicalLine {
    text: String,
    /// 按结束字节单调递增存储 span，以二分查替代按 UTF-8 字节展开的 32B/byte 映射表。
    spans: Vec<SpanEntry>,
}

impl LogicalLine {
    /// 以二分查定位指定字节所在的真实终端单元格范围。
    ///
    /// @author kongweiguang
    fn cell_at(&self, byte_index: usize) -> Option<(TerminalPoint, TerminalPoint)> {
        let index = self
            .spans
            .partition_point(|entry| entry.end_byte <= byte_index);
        self.spans.get(index).map(|entry| (entry.start, entry.end))
    }
}

struct Candidate {
    line: usize,
    bytes: Range<usize>,
    text: String,
    kind: QuickSelectKind,
    range: Range<TerminalPoint>,
}

/// 对可见逻辑行按优先级选择不重叠实体，同文去重后最多分配 128 个无前缀冲突标签。
/// 固定表达式若编译失败则明确返回错误，调用方不能把配置缺陷误认为没有实体。
///
/// @author kongweiguang
pub fn find_quick_select(snapshot: &RenderSnapshot) -> Result<Vec<QuickSelectMatch>, regex::Error> {
    let patterns = patterns()?;
    let lines = logical_lines(snapshot);
    let mut accepted: Vec<Candidate> = Vec::new();
    let mut occupied: Vec<Vec<Range<usize>>> = (0..lines.len()).map(|_| Vec::new()).collect();
    let mut seen = HashSet::new();
    for (kind, regex) in patterns {
        for (line_index, line) in lines.iter().enumerate() {
            for found in regex.find_iter(&line.text) {
                let start = found.start();
                let mut end = found.end();
                if *kind == QuickSelectKind::Url || *kind == QuickSelectKind::Path {
                    while end > start
                        && line
                            .text
                            .as_bytes()
                            .get(end - 1)
                            .is_some_and(|byte| b".,;:!?)]}".contains(byte))
                    {
                        end -= 1;
                    }
                }
                let Some(value) = line.text.get(start..end) else {
                    continue;
                };
                if value.is_empty() || !valid_match(*kind, &line.text, start, end, value) {
                    continue;
                }
                if occupied[line_index]
                    .iter()
                    .any(|range| start < range.end && range.start < end)
                {
                    continue;
                }
                occupied[line_index].push(start..end);
                if !seen.insert(value.to_owned()) {
                    continue;
                }
                let Some((first, _)) = line.cell_at(start) else {
                    continue;
                };
                let Some((_, last)) = end.checked_sub(1).and_then(|index| line.cell_at(index))
                else {
                    continue;
                };
                accepted.push(Candidate {
                    line: line_index,
                    bytes: start..end,
                    text: value.to_owned(),
                    kind: *kind,
                    range: first..last,
                });
                if accepted.len() == 128 {
                    break;
                }
            }
            if accepted.len() == 128 {
                break;
            }
        }
        if accepted.len() == 128 {
            break;
        }
    }
    accepted.sort_by_key(|item| (item.line, item.bytes.start));
    let two_letters = accepted.len() > 26;
    Ok(accepted
        .into_iter()
        .enumerate()
        .map(|(index, item)| {
            let hint = if two_letters {
                format!(
                    "{}{}",
                    char::from(b'a' + (index / 26) as u8),
                    char::from(b'a' + (index % 26) as u8)
                )
            } else {
                char::from(b'a' + index as u8).to_string()
            };
            QuickSelectMatch {
                hint,
                text: item.text,
                kind: item.kind,
                range: item.range,
            }
        })
        .collect())
}

/// 精确标签立即返回命中；其余输入只筛选原列表，允许调用方维持自己的提示会话。
///
/// @author kongweiguang
pub fn filter_quick_select(matches: &[QuickSelectMatch], typed_prefix: &str) -> QuickSelectFilter {
    if let Some(found) = matches.iter().find(|item| item.hint == typed_prefix) {
        return QuickSelectFilter::Exact(found.clone());
    }
    QuickSelectFilter::Candidates(
        matches
            .iter()
            .filter(|item| item.hint.starts_with(typed_prefix))
            .cloned()
            .collect(),
    )
}

/// 正则集中初始化一次；固定表达式若无效则向调用方返回错误而非静默漏报。
///
/// @author kongweiguang
fn patterns() -> Result<&'static [(QuickSelectKind, Regex)], regex::Error> {
    static PATTERNS: OnceLock<Result<Vec<(QuickSelectKind, Regex)>, regex::Error>> =
        OnceLock::new();
    PATTERNS.get_or_init(|| [
        (QuickSelectKind::Url, r#"(?i)https?://[^\s<>"']+"#),
        (QuickSelectKind::Uuid, r"(?i)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}"),
        (QuickSelectKind::Ipv4, r"[0-9]{1,3}(?:\.[0-9]{1,3}){3}"),
        (QuickSelectKind::Path, r#"(?i)(?:[a-z]:[\\/]|\\\\|/|\.{1,2}[\\/]|(?:[a-z0-9_~.-]+[\\/])+)[^\s<>"'|]+|[a-z0-9_-]+\.(?:rs|toml|json|yaml|yml|md|txt|py|js|ts|tsx|jsx|java|go|c|cpp|h|sh|ps1)\b"#),
        (QuickSelectKind::GitCommitHash, r"(?i)[0-9a-f]{7,40}"),
    ].into_iter().map(|(kind, pattern)| Regex::new(pattern).map(|regex| (kind, regex))).collect()).as_deref().map_err(Clone::clone)
}

/// 根据真实 span 拼接软换行，插入未覆盖列的空白，避免跨样式或宽字错映射。
///
/// @author kongweiguang
fn logical_lines(snapshot: &RenderSnapshot) -> Vec<LogicalLine> {
    let mut lines = Vec::new();
    let mut current = LogicalLine {
        text: String::new(),
        spans: Vec::new(),
    };
    for row in snapshot.rows.iter() {
        let mut column = 0u16;
        for run in row.runs.iter() {
            for span in run.cell_spans.iter() {
                let Some(text) = run.text.get(span.byte_range.clone()) else {
                    continue;
                };
                if span.column_range.start >= snapshot.size.columns()
                    || span.column_range.end <= span.column_range.start
                {
                    continue;
                }
                while column < span.column_range.start {
                    let point = TerminalPoint {
                        line: row.absolute_line,
                        column,
                    };
                    let end = TerminalPoint {
                        line: row.absolute_line,
                        column: column.saturating_add(1),
                    };
                    current.text.push(' ');
                    current.spans.push(SpanEntry {
                        end_byte: current.text.len(),
                        start: point,
                        end,
                    });
                    column = column.saturating_add(1);
                }
                let start = TerminalPoint {
                    line: row.absolute_line,
                    column: span.column_range.start,
                };
                let end = TerminalPoint {
                    line: row.absolute_line,
                    column: span.column_range.end.min(snapshot.size.columns()),
                };
                current.text.push_str(text);
                current.spans.push(SpanEntry {
                    end_byte: current.text.len(),
                    start,
                    end,
                });
                column = column.max(span.column_range.end);
            }
        }
        if !row.wrapped {
            lines.push(current);
            current = LogicalLine {
                text: String::new(),
                spans: Vec::new(),
            };
        }
    }
    if !current.text.is_empty() {
        lines.push(current);
    }
    lines
}

/// 使用解析器与邻接边界排除非法 IPv4、纯数字哈希和长标识符的子串。
///
/// @author kongweiguang
fn valid_match(kind: QuickSelectKind, line: &str, start: usize, end: usize, value: &str) -> bool {
    let before = line.get(..start).and_then(|text| text.chars().next_back());
    let after = line.get(end..).and_then(|text| text.chars().next());
    let identifier = |character: char| character.is_ascii_alphanumeric() || character == '_';
    let adjacent_ip_digit = |prefix: bool| {
        if prefix {
            line.get(..start)
                .and_then(|text| text.strip_suffix('.'))
                .and_then(|text| text.chars().next_back())
                .is_some_and(|character| character.is_ascii_digit())
        } else {
            line.get(end..)
                .and_then(|text| text.strip_prefix('.'))
                .and_then(|text| text.chars().next())
                .is_some_and(|character| character.is_ascii_digit())
        }
    };
    match kind {
        QuickSelectKind::Ipv4 => {
            value.parse::<std::net::Ipv4Addr>().is_ok()
                && !before.is_some_and(identifier)
                && !after.is_some_and(identifier)
                && !adjacent_ip_digit(true)
                && !adjacent_ip_digit(false)
        }
        QuickSelectKind::GitCommitHash => {
            value.bytes().any(|byte| byte.is_ascii_alphabetic())
                && !before.is_some_and(identifier)
                && !after.is_some_and(identifier)
        }
        QuickSelectKind::Uuid => !before.is_some_and(identifier) && !after.is_some_and(identifier),
        QuickSelectKind::Url | QuickSelectKind::Path => true,
    }
}
