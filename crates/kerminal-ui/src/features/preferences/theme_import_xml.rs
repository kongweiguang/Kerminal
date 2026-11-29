//! 不访问外部 DTD 的有界 iTerm2 XML plist 解析。
//!
//! @author kongweiguang

use super::{INVALID_COLORS, INVALID_XML, MAX_XML_DEPTH, MAX_XML_NODES, ParsedTheme, theme_name};
use kerminal_application::{AppError, AppResult};
use std::collections::BTreeMap;

#[derive(Debug)]
struct XmlNode {
    tag: String,
    text: String,
    children: Vec<XmlNode>,
}

/// 只解析 plist 的 XML 数据，不解析外部 DTD 或实体，防止导入文件读取本机或访问网络。
/// @author kongweiguang
pub(super) fn parse_itermcolors(source: &str, fallback_name: &str) -> AppResult<ParsedTheme> {
    if !source.chars().all(valid_xml_character) {
        return Err(AppError::invalid(INVALID_XML));
    }
    let mut parser = XmlReader {
        source,
        pos: 0,
        nodes: 0,
    };
    parser.misc(true)?;
    let root = parser.node(0)?;
    parser.misc(false)?;
    if parser.pos != source.len()
        || root.tag != "plist"
        || !root.text.trim().is_empty()
        || root.children.len() != 1
    {
        return Err(AppError::invalid(INVALID_XML));
    }
    let entries = xml_dict(&root.children[0])?;
    let get_color = |name: &str| -> AppResult<String> {
        let node = entries
            .get(name)
            .ok_or_else(|| AppError::invalid(INVALID_COLORS))?;
        let components = xml_dict(node)?;
        let component = |key: &str| -> AppResult<u8> {
            let node = components
                .get(key)
                .ok_or_else(|| AppError::invalid(INVALID_COLORS))?;
            // Apple plist 允许纯 0/1 等整数 RGB 分量以 <integer> 序列化。
            if !matches!(node.tag.as_str(), "real" | "integer") || !node.children.is_empty() {
                return Err(AppError::invalid(INVALID_COLORS));
            }
            let value: f64 = node
                .text
                .trim()
                .parse()
                .map_err(|_| AppError::invalid(INVALID_COLORS))?;
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(AppError::invalid(INVALID_COLORS));
            }
            Ok((value * 255.0).round() as u8)
        };
        Ok(format!(
            "#{:02X}{:02X}{:02X}",
            component("Red Component")?,
            component("Green Component")?,
            component("Blue Component")?
        ))
    };
    let mut ansi = Vec::with_capacity(16);
    for index in 0..16 {
        ansi.push(get_color(&format!("Ansi {index} Color"))?);
    }
    Ok(ParsedTheme {
        name: theme_name(fallback_name)?,
        foreground: get_color("Foreground Color")?,
        background: get_color("Background Color")?,
        cursor: get_color("Cursor Color")?,
        ansi: ansi
            .try_into()
            .map_err(|_| AppError::invalid(INVALID_COLORS))?,
    })
}

/// plist 字典必须严格交替 key/value，重复键无法无歧义决定最终色值。
/// @author kongweiguang
fn xml_dict(node: &XmlNode) -> AppResult<BTreeMap<&str, &XmlNode>> {
    if node.tag != "dict" || !node.text.trim().is_empty() || !node.children.len().is_multiple_of(2)
    {
        return Err(AppError::invalid(INVALID_XML));
    }
    let mut entries = BTreeMap::new();
    for pair in node.children.as_chunks::<2>().0 {
        let key = &pair[0];
        if key.tag != "key"
            || !key.children.is_empty()
            || entries.insert(key.text.as_str(), &pair[1]).is_some()
        {
            return Err(AppError::invalid(INVALID_XML));
        }
    }
    Ok(entries)
}

struct XmlReader<'a> {
    source: &'a str,
    pos: usize,
    nodes: usize,
}

impl XmlReader<'_> {
    /// 标点匹配只消费已验证的 UTF-8 边界，剩余文本借用原输入而不复制。
    /// @author kongweiguang
    fn rest(&self) -> &str {
        &self.source[self.pos..]
    }

    /// XML 属性和元素之间仅允许标准 ASCII 空白。
    /// @author kongweiguang
    fn whitespace(&mut self) {
        while self
            .rest()
            .as_bytes()
            .first()
            .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
        {
            self.pos += 1;
        }
    }

    /// 跳过声明、注释及不含内部子集的 plist DOCTYPE，不访问外部 DTD。
    /// @author kongweiguang
    fn misc(&mut self, allow_doctype: bool) -> AppResult<()> {
        let mut doctype_seen = false;
        loop {
            self.whitespace();
            if self.rest().starts_with("<!--") {
                self.comment()?;
            } else if self.rest().starts_with("<?") {
                let start = self.pos;
                self.pos += 2;
                let target = self.name()?;
                if target.eq_ignore_ascii_case("xml")
                    && (target != "xml" || start != 0 || !allow_doctype)
                {
                    return Err(AppError::invalid(INVALID_XML));
                }
                let end = self
                    .rest()
                    .find("?>")
                    .ok_or_else(|| AppError::invalid(INVALID_XML))?;
                if end > 0
                    && !self
                        .rest()
                        .as_bytes()
                        .first()
                        .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
                {
                    return Err(AppError::invalid(INVALID_XML));
                }
                if target == "xml" {
                    xml_declaration(&self.rest()[..end])?;
                }
                self.pos += end + 2;
            } else if self.rest().starts_with("<!DOCTYPE") && allow_doctype && !doctype_seen {
                self.doctype()?;
                doctype_seen = true;
            } else {
                return Ok(());
            }
        }
    }

    /// 外部标识只做语法校验，不读取 DTD；内部子集和实体声明一律拒绝。
    /// @author kongweiguang
    fn doctype(&mut self) -> AppResult<()> {
        self.pos += "<!DOCTYPE".len();
        let previous = self.pos;
        self.whitespace();
        if previous == self.pos || self.name()? != "plist" {
            return Err(AppError::invalid(INVALID_XML));
        }
        let before_space = self.pos;
        self.whitespace();
        if self.rest().starts_with('>') {
            self.pos += 1;
            return Ok(());
        }
        if self.pos == before_space {
            return Err(AppError::invalid(INVALID_XML));
        }
        let keyword = self.name()?;
        let literal_count = match keyword.as_str() {
            "SYSTEM" => 1,
            "PUBLIC" => 2,
            _ => return Err(AppError::invalid(INVALID_XML)),
        };
        for _ in 0..literal_count {
            let before_space = self.pos;
            self.whitespace();
            if self.pos == before_space {
                return Err(AppError::invalid(INVALID_XML));
            }
            let quote = self
                .rest()
                .as_bytes()
                .first()
                .copied()
                .ok_or_else(|| AppError::invalid(INVALID_XML))?;
            if !matches!(quote, b'\'' | b'"') {
                return Err(AppError::invalid(INVALID_XML));
            }
            self.pos += 1;
            let end = self
                .rest()
                .find(char::from(quote))
                .ok_or_else(|| AppError::invalid(INVALID_XML))?;
            if self.rest()[..end].contains('<') || self.rest()[..end].chars().any(char::is_control)
            {
                return Err(AppError::invalid(INVALID_XML));
            }
            self.pos += end + 1;
        }
        self.whitespace();
        if !self.rest().starts_with('>') {
            return Err(AppError::invalid(INVALID_XML));
        }
        self.pos += 1;
        Ok(())
    }

    /// XML 注释不能包含双连字符，以免伪造结束边界。
    /// @author kongweiguang
    fn comment(&mut self) -> AppResult<()> {
        let end = self
            .rest()
            .find("-->")
            .ok_or_else(|| AppError::invalid(INVALID_XML))?;
        if end < 4 || self.rest()[4..end].contains("--") {
            return Err(AppError::invalid(INVALID_XML));
        }
        self.pos += end + 3;
        Ok(())
    }

    /// 名称只接受 plist 所需的 XML 名称字符，避免把标点当成标签边界。
    /// @author kongweiguang
    fn name(&mut self) -> AppResult<String> {
        let start = self.pos;
        while self.rest().as_bytes().first().is_some_and(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b':' | b'.')
        }) {
            self.pos += 1;
        }
        let name = &self.source[start..self.pos];
        if name.is_empty() || !name.as_bytes()[0].is_ascii_alphabetic() {
            return Err(AppError::invalid(INVALID_XML));
        }
        Ok(name.to_owned())
    }

    /// 每个元素和属性严格闭合；递归深度及节点数同时有界，损坏输入不能耗尽栈或内存。
    /// @author kongweiguang
    fn node(&mut self, depth: usize) -> AppResult<XmlNode> {
        if depth >= MAX_XML_DEPTH || self.nodes >= MAX_XML_NODES || !self.rest().starts_with('<') {
            return Err(AppError::invalid(INVALID_XML));
        }
        self.nodes += 1;
        self.pos += 1;
        let tag = self.name()?;
        let mut attributes = BTreeMap::new();
        loop {
            let before = self.pos;
            self.whitespace();
            if self.rest().starts_with("/>") {
                self.pos += 2;
                return Ok(XmlNode {
                    tag,
                    text: String::new(),
                    children: Vec::new(),
                });
            }
            if self.rest().starts_with('>') {
                self.pos += 1;
                break;
            }
            if self.pos == before {
                return Err(AppError::invalid(INVALID_XML));
            }
            let name = self.name()?;
            self.whitespace();
            if !self.rest().starts_with('=') {
                return Err(AppError::invalid(INVALID_XML));
            }
            self.pos += 1;
            self.whitespace();
            let quote = self
                .rest()
                .as_bytes()
                .first()
                .copied()
                .ok_or_else(|| AppError::invalid(INVALID_XML))?;
            if !matches!(quote, b'"' | b'\'') {
                return Err(AppError::invalid(INVALID_XML));
            }
            self.pos += 1;
            let end = self
                .rest()
                .find(char::from(quote))
                .ok_or_else(|| AppError::invalid(INVALID_XML))?;
            let raw = &self.rest()[..end];
            if raw.contains('<') || attributes.insert(name, decode_xml(raw)?).is_some() {
                return Err(AppError::invalid(INVALID_XML));
            }
            self.pos += end + 1;
        }
        let mut text = String::new();
        let mut children = Vec::new();
        loop {
            if self.rest().starts_with("</") {
                self.pos += 2;
                let closing = self.name()?;
                self.whitespace();
                if closing != tag || !self.rest().starts_with('>') {
                    return Err(AppError::invalid(INVALID_XML));
                }
                self.pos += 1;
                return Ok(XmlNode {
                    tag,
                    text,
                    children,
                });
            }
            if self.rest().starts_with("<!--") {
                self.comment()?;
                continue;
            }
            if self.rest().starts_with("<![CDATA[") {
                let end = self
                    .rest()
                    .find("]]>")
                    .ok_or_else(|| AppError::invalid(INVALID_XML))?;
                text.push_str(&self.rest()[9..end]);
                self.pos += end + 3;
                continue;
            }
            if self.rest().starts_with('<') {
                children.push(self.node(depth + 1)?);
            } else {
                let end = self
                    .rest()
                    .find('<')
                    .ok_or_else(|| AppError::invalid(INVALID_XML))?;
                let raw = &self.rest()[..end];
                if raw.contains("]]>") {
                    return Err(AppError::invalid(INVALID_XML));
                }
                text.push_str(&decode_xml(raw)?);
                self.pos += end;
            }
        }
    }
}

/// XML 声明只接受 UTF-8 的标准版本和可选 standalone，不能把不受支持的编码误当作 UTF-8。
/// @author kongweiguang
fn xml_declaration(source: &str) -> AppResult<()> {
    let mut parser = XmlReader {
        source,
        pos: 0,
        nodes: 0,
    };
    let mut attributes = Vec::new();
    while !parser.rest().is_empty() {
        let previous = parser.pos;
        parser.whitespace();
        if parser.rest().is_empty() {
            break;
        }
        if parser.pos == previous {
            return Err(AppError::invalid(INVALID_XML));
        }
        let key = parser.name()?;
        parser.whitespace();
        if !parser.rest().starts_with('=') {
            return Err(AppError::invalid(INVALID_XML));
        }
        parser.pos += 1;
        parser.whitespace();
        let quote = parser
            .rest()
            .as_bytes()
            .first()
            .copied()
            .ok_or_else(|| AppError::invalid(INVALID_XML))?;
        if !matches!(quote, b'\'' | b'"') {
            return Err(AppError::invalid(INVALID_XML));
        }
        parser.pos += 1;
        let end = parser
            .rest()
            .find(char::from(quote))
            .ok_or_else(|| AppError::invalid(INVALID_XML))?;
        let value = parser.rest()[..end].to_owned();
        parser.pos += end + 1;
        attributes.push((key, value));
    }
    if attributes
        .first()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        != Some(("version", "1.0"))
    {
        return Err(AppError::invalid(INVALID_XML));
    }
    let mut seen_encoding = false;
    let mut seen_standalone = false;
    for (key, value) in attributes.iter().skip(1) {
        match key.as_str() {
            "encoding"
                if !seen_encoding && !seen_standalone && value.eq_ignore_ascii_case("utf-8") =>
            {
                seen_encoding = true
            }
            "standalone" if !seen_standalone && matches!(value.as_str(), "yes" | "no") => {
                seen_standalone = true
            }
            _ => return Err(AppError::invalid(INVALID_XML)),
        }
    }
    Ok(())
}

/// XML 1.0 只允许规定的字符范围，数值实体也必须遵守同一边界。
/// @author kongweiguang
fn valid_xml_character(ch: char) -> bool {
    matches!(u32::from(ch), 0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF)
}

/// 只解码 XML 内建实体和数值实体；禁止未声明或无效字符进入键和值。
/// @author kongweiguang
fn decode_xml(source: &str) -> AppResult<String> {
    let mut result = String::new();
    let mut rest = source;
    while let Some(index) = rest.find('&') {
        result.push_str(&rest[..index]);
        rest = &rest[index + 1..];
        let end = rest
            .find(';')
            .ok_or_else(|| AppError::invalid(INVALID_XML))?;
        let entity = &rest[..end];
        let decoded = match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let value = if let Some(hex) = entity.strip_prefix("#x") {
                    u32::from_str_radix(hex, 16).ok()
                } else if let Some(decimal) = entity.strip_prefix('#') {
                    decimal.parse::<u32>().ok()
                } else {
                    None
                };
                value
                    .and_then(char::from_u32)
                    .ok_or_else(|| AppError::invalid(INVALID_XML))?
            }
        };
        if !valid_xml_character(decoded) {
            return Err(AppError::invalid(INVALID_XML));
        }
        result.push(decoded);
        rest = &rest[end + 1..];
    }
    result.push_str(rest);
    if !result.chars().all(valid_xml_character) {
        return Err(AppError::invalid(INVALID_XML));
    }
    Ok(result)
}
