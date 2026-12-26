//! 结构感知分块。
//!
//! 分块是纯领域逻辑：输入为解析后的章节，输出为带标题路径的证据块草案，
//! 不依赖任何解析器或存储实现。

use super::document::ParsedDocument;
use super::text::split_sentences;

/// 结构感知分块配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkingConfig {
    /// 尽量靠近的目标字符数（Unicode 标量值数量）。
    pub target_chars: usize,
    /// 单个非代码块分块的字符数硬上限；超长单句在上限处切分。
    pub max_chars: usize,
}

impl Default for ChunkingConfig {
    fn default() -> Self {
        Self {
            target_chars: 1000,
            max_chars: 1200,
        }
    }
}

impl ChunkingConfig {
    /// 返回参与文档身份计算的分块策略指纹。
    ///
    /// 修改分块算法时应递增算法版本，使相同原文按新策略重新建立索引。
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let max_chars = self.max_chars.max(1);
        let target_chars = self.target_chars.max(1).min(max_chars);
        format!("chunker-v3:target={target_chars}:max={max_chars}:overlap=1sentence")
    }
}

/// 分块结果草案，由存储层分配最终 ID。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkDraft {
    /// 文档内的块序号，从 0 开始。
    pub ordinal: usize,
    /// 标题路径。
    pub heading_path: String,
    /// 章节标题。
    pub section_title: String,
    /// 块内容（规范化 `Markdown`）。
    pub content: String,
}

/// 将解析后的文档切分为可索引的证据块。
///
/// 规则：
/// - 按章节顺序分块，块不跨章节；
/// - 正文尽量靠近 `target_chars`，且不超过 `max_chars`；
/// - 完整文本块（段落、列表、表格）保留原有换行与 Markdown 结构，不被压平成一行；
/// - 纯链接导航块（`[Source](…)`、页内锚点、目录列表）不进入索引；
/// - 围栏代码块保持完整；能放入当前块且不超过硬上限时与相邻正文合并，超过上限时独占一个块；
/// - 仅对超过硬上限的块按行/句拆分，相邻块重叠上一块的最后一个单元（长度不超过上限的二分之一）；
/// - 超过硬上限的单句优先在空白字符处、否则按 Unicode 字符边界切分。
#[must_use]
pub fn chunk_document(document: &ParsedDocument, config: &ChunkingConfig) -> Vec<ChunkDraft> {
    let max_chars = config.max_chars.max(1);
    let target_chars = config.target_chars.max(1).min(max_chars);
    let mut drafts = Vec::new();
    for section in &document.sections {
        for content in chunk_text(&section.content, target_chars, max_chars) {
            drafts.push(ChunkDraft {
                ordinal: drafts.len(),
                heading_path: section.heading_path.clone(),
                section_title: section.section_title.clone(),
                content,
            });
        }
    }
    drafts
}

/// 一个以空行分隔的原始文本块。
struct Block {
    text: String,
    is_code: bool,
}

/// 将章节正文按空行拆分为文本块，并识别围栏代码块。
fn split_blocks(text: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut current = String::new();
    let mut current_is_code = false;
    let mut fence: Option<(char, usize)> = None;

    for line in text.lines() {
        let trimmed_start = line.trim_start();
        if let Some((fence_char, fence_len)) = fence {
            current.push_str(line);
            current.push('\n');
            if is_closing_fence(line, fence_char, fence_len) {
                push_block(&mut blocks, &mut current, true);
                fence = None;
                current_is_code = false;
            }
            continue;
        }
        if let Some((fence_char, fence_len)) = parse_opening_fence(line) {
            push_block(&mut blocks, &mut current, current_is_code);
            fence = Some((fence_char, fence_len));
            current_is_code = true;
            current.push_str(line);
            current.push('\n');
            continue;
        }
        if trimmed_start.is_empty() {
            push_block(&mut blocks, &mut current, current_is_code);
            current_is_code = false;
            continue;
        }
        current.push_str(line);
        current.push('\n');
    }
    push_block(
        &mut blocks,
        &mut current,
        fence.is_some() || current_is_code,
    );
    blocks
}

/// 识别围栏代码块起始行，返回（围栏字符，围栏长度）。
///
/// 遵循 `CommonMark` 惯例：起始围栏允许至多 3 个前导空格；4 个及以上空格的缩进属于缩进代码块，
/// 反引号围栏的信息串中不允许再包含反引号，避免行内 `` ``` `` 片段误判为围栏。
fn parse_opening_fence(line: &str) -> Option<(char, usize)> {
    let rest = line.strip_prefix(' ').unwrap_or(line);
    let rest = rest.strip_prefix(' ').unwrap_or(rest);
    let rest = rest.strip_prefix(' ').unwrap_or(rest);
    if rest.starts_with(' ') {
        return None;
    }
    let fence_char = rest.chars().next()?;
    if fence_char != '`' && fence_char != '~' {
        return None;
    }
    let fence_len = rest.chars().take_while(|c| *c == fence_char).count();
    if fence_len < 3 {
        return None;
    }
    if fence_char == '`' && rest[fence_len..].contains('`') {
        return None;
    }
    Some((fence_char, fence_len))
}

/// 判断一行是否为围栏代码块的结束行（至多 3 个前导空格，围栏后仅允许空白字符）。
fn is_closing_fence(line: &str, fence_char: char, fence_len: usize) -> bool {
    let trimmed_start = line.trim_start_matches(' ');
    if line.len() - trimmed_start.len() > 3 {
        return false;
    }
    let closing_len = trimmed_start
        .chars()
        .take_while(|c| *c == fence_char)
        .count();
    closing_len >= fence_len && trimmed_start[closing_len..].trim().is_empty()
}

/// 将当前累积内容作为文本块提交。
fn push_block(blocks: &mut Vec<Block>, current: &mut String, is_code: bool) {
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        blocks.push(Block {
            text: trimmed.to_string(),
            is_code,
        });
    }
    current.clear();
}

/// 将章节正文分块。
///
/// 完整文本块优先整体保留；只有超过硬上限的块才会拆分为行/句单元再打包。
fn chunk_text(text: &str, target_chars: usize, max_chars: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0_usize;

    for block in split_blocks(text) {
        if !block.is_code && is_navigation_block(&block.text) {
            continue;
        }
        let block_chars = block.text.chars().count();
        if block.is_code {
            if block_chars > max_chars {
                // 超长代码块保持完整并独占一个块，避免破坏语法结构。
                flush_current(&mut chunks, &mut current, &mut current_chars);
                chunks.push(block.text);
            } else if current.is_empty() {
                current.push_str(&block.text);
                current_chars = block_chars;
            } else if current_chars + 2 + block_chars <= max_chars {
                current.push_str("\n\n");
                current.push_str(&block.text);
                current_chars += 2 + block_chars;
            } else {
                flush_current(&mut chunks, &mut current, &mut current_chars);
                current.push_str(&block.text);
                current_chars = block_chars;
            }
            continue;
        }
        if block_chars > max_chars {
            flush_current(&mut chunks, &mut current, &mut current_chars);
            chunks.extend(pack_long_block(&block.text, target_chars, max_chars));
            continue;
        }
        if current.is_empty() {
            current.push_str(&block.text);
            current_chars = block_chars;
        } else if current_chars + 2 + block_chars <= target_chars {
            current.push_str("\n\n");
            current.push_str(&block.text);
            current_chars += 2 + block_chars;
        } else {
            flush_current(&mut chunks, &mut current, &mut current_chars);
            current.push_str(&block.text);
            current_chars = block_chars;
        }
    }
    flush_current(&mut chunks, &mut current, &mut current_chars);
    chunks
}

/// 将超过硬上限的文本块拆成行/句单元并打包。
///
/// 每个非空行是一个单元（保留换行分隔）；超长行再按句切分（保留空格分隔）。
/// 新块会重叠上一块最后一个单元，但重叠单元长度不得超过 `max_chars / 2`，
/// 防止被压缩成单行的长列表或目录在后续块中整段重复。
fn pack_long_block(text: &str, target_chars: usize, max_chars: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0_usize;
    let mut last_unit = String::new();
    let overlap_cap = max_chars / 2;

    for line in text.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            continue;
        }
        let mut units: Vec<(String, bool)> = Vec::new();
        if line.chars().count() <= max_chars {
            units.push((line.to_string(), true));
        } else {
            let mut starts_line = true;
            for sentence in split_sentences(line) {
                let sentence = sentence.trim();
                if sentence.is_empty() {
                    continue;
                }
                if sentence.chars().count() > max_chars {
                    for piece in split_oversized(sentence, max_chars) {
                        units.push((piece, starts_line));
                        starts_line = false;
                    }
                } else {
                    units.push((sentence.to_string(), starts_line));
                    starts_line = false;
                }
            }
        }
        for (unit, starts_line) in units {
            let unit_chars = unit.chars().count();
            let separator = if starts_line { "\n" } else { " " };
            let separator_chars = separator.len();
            if current.is_empty() {
                current.push_str(&unit);
                current_chars = unit_chars;
                last_unit = unit;
                continue;
            }
            if current_chars + separator_chars + unit_chars <= target_chars {
                current.push_str(separator);
                current.push_str(&unit);
                current_chars += separator_chars + unit_chars;
                last_unit = unit;
                continue;
            }
            chunks.push(std::mem::take(&mut current));
            let overlap_chars = last_unit.chars().count();
            let overlapped_chars = overlap_chars + separator_chars + unit_chars;
            if overlap_chars > 0 && overlap_chars <= overlap_cap && overlapped_chars <= max_chars {
                current.push_str(&last_unit);
                current.push_str(separator);
                current.push_str(&unit);
                current_chars = overlapped_chars;
            } else {
                current.push_str(&unit);
                current_chars = unit_chars;
            }
            last_unit = unit;
        }
    }
    flush_current(&mut chunks, &mut current, &mut current_chars);
    chunks
}

/// 判断一个非代码块是否只是导航/链接容器（`[Source](…)`、面包屑、页内目录等）。
///
/// 判定只依赖 Markdown 结构，不依赖具体站点：
/// - 至多两个链接且链接标签外没有任何字母数字字符（`[Source](…)`、`[serde](…)::[ser](…)`）；
/// - 全部链接都是页内锚点（`#…`），且链接标签外几乎没有正文（rustdoc 的 `[§](#…)` 与页内目录）。
///
/// 指向其它页面的链接列表（例如 rustdoc 的 Implementors 列表）会被保留。
fn is_navigation_block(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut link_count = 0_usize;
    let mut fragment_links = 0_usize;
    let mut label_alnum = 0_usize;
    let mut plain_alnum = 0_usize;
    let mut index = 0_usize;
    while index < chars.len() {
        if chars[index] == '['
            && let Some(link) = parse_markdown_link(&chars, index)
        {
            link_count += 1;
            if link.fragment {
                fragment_links += 1;
            }
            label_alnum += chars[index + 1..link.label_end]
                .iter()
                .filter(|c| c.is_alphanumeric())
                .count();
            index = link.end;
            continue;
        }
        if chars[index].is_alphanumeric() {
            plain_alnum += 1;
        }
        index += 1;
    }
    if link_count == 0 {
        return false;
    }
    // 列表块（如 rustdoc 的 Implementors 列表）承载“哪些类型实现了该 trait”这类事实，不能当导航丢弃。
    if !has_list_marker(text) && link_count <= 2 && plain_alnum == 0 && label_alnum <= 12 {
        return true;
    }
    fragment_links == link_count && link_count >= 2 && plain_alnum <= 12
}

/// 判断文本是否包含 Markdown 列表项行（`- `、`* `、`+ ` 或 `1. `）。
fn has_list_marker(text: &str) -> bool {
    text.lines().any(|line| {
        let trimmed = line.trim_start();
        trimmed.starts_with("- ")
            || trimmed.starts_with("* ")
            || trimmed.starts_with("+ ")
            || trimmed.find(". ").is_some_and(|index| {
                index > 0 && trimmed[..index].chars().all(|c| c.is_ascii_digit())
            })
    })
}

/// 解析从 `start` 处 `[` 开始的 Markdown 链接，返回标签结束位置、整体结束位置与是否页内锚点。
struct ParsedLink {
    label_end: usize,
    end: usize,
    fragment: bool,
}

fn parse_markdown_link(chars: &[char], start: usize) -> Option<ParsedLink> {
    let label_end = matching_delimiter(chars, start, '[', ']')?;
    let next = chars.get(label_end + 1).copied()?;
    if next == '(' {
        let target_end = matching_delimiter(chars, label_end + 1, '(', ')')?;
        let target: String = chars[label_end + 2..target_end].iter().collect();
        return Some(ParsedLink {
            label_end,
            end: target_end + 1,
            fragment: target.trim_start().starts_with('#'),
        });
    }
    if next == '[' {
        let reference_end = matching_delimiter(chars, label_end + 1, '[', ']')?;
        return Some(ParsedLink {
            label_end,
            end: reference_end + 1,
            fragment: false,
        });
    }
    None
}

/// 从 `start` 处的开括号出发，返回匹配闭括号的下标（支持下嵌套）。
fn matching_delimiter(chars: &[char], start: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 0_usize;
    for (offset, character) in chars[start..].iter().enumerate() {
        if *character == open {
            depth += 1;
        } else if *character == close {
            depth -= 1;
            if depth == 0 {
                return Some(start + offset);
            }
        }
    }
    None
}

/// 提交当前累积的非代码块内容。
fn flush_current(chunks: &mut Vec<String>, current: &mut String, current_chars: &mut usize) {
    if !current.is_empty() {
        chunks.push(std::mem::take(current));
        *current_chars = 0;
    }
}

/// 在字符边界处切分超过硬上限的单句，优先在空白字符处断开。
fn split_oversized(text: &str, max_chars: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut pieces = Vec::new();
    let mut start = 0_usize;
    while start < chars.len() {
        let mut end = (start + max_chars).min(chars.len());
        if end < chars.len()
            && let Some(offset) = chars[start..end].iter().rposition(|c| c.is_whitespace())
            && offset > 0
            && offset >= max_chars / 2
        {
            end = start + offset;
        }
        let piece: String = chars[start..end].iter().collect();
        let trimmed = piece.trim();
        if !trimmed.is_empty() {
            pieces.push(trimmed.to_string());
        }
        start = if end == start { start + 1 } else { end };
    }
    pieces
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;
    use crate::domain::document::ParsedSection;

    fn parsed(sections: Vec<(&str, &str, &str)>) -> ParsedDocument {
        ParsedDocument {
            title: "Doc".to_string(),
            normalized_content: String::new(),
            sections: sections
                .into_iter()
                .map(|(heading_path, section_title, content)| ParsedSection {
                    heading_path: heading_path.to_string(),
                    section_title: section_title.to_string(),
                    content: content.to_string(),
                })
                .collect(),
        }
    }

    #[test]
    fn chunking_fingerprint_tracks_effective_limits_and_policy() {
        assert_eq!(
            ChunkingConfig {
                target_chars: 0,
                max_chars: 0
            }
            .fingerprint(),
            ChunkingConfig {
                target_chars: 1,
                max_chars: 1
            }
            .fingerprint()
        );
        assert_ne!(
            ChunkingConfig {
                target_chars: 20,
                max_chars: 30
            }
            .fingerprint(),
            ChunkingConfig {
                target_chars: 21,
                max_chars: 30
            }
            .fingerprint()
        );
        assert_ne!(
            ChunkingConfig {
                target_chars: 20,
                max_chars: 30
            }
            .fingerprint(),
            ChunkingConfig {
                target_chars: 20,
                max_chars: 31
            }
            .fingerprint()
        );
        assert_eq!(ChunkingConfig::default().target_chars, 1000);
        assert_eq!(ChunkingConfig::default().max_chars, 1200);
    }

    #[test]
    fn packs_blocks_within_limit_without_crossing_sections() {
        let doc = parsed(vec![
            (
                "Doc > Install",
                "Install",
                "first paragraph\n\nsecond paragraph",
            ),
            ("Doc > Usage", "Usage", "third paragraph"),
        ]);
        let chunks = chunk_document(
            &doc,
            &ChunkingConfig {
                target_chars: 40,
                max_chars: 40,
            },
        );
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].content, "first paragraph\n\nsecond paragraph");
        assert_eq!(chunks[0].heading_path, "Doc > Install");
        assert_eq!(chunks[1].heading_path, "Doc > Usage");
        assert_eq!(chunks[1].ordinal, 1);
    }

    #[test]
    fn splits_large_section_and_keeps_code_fence_intact() {
        let code = "```rust\nfn main() {\n    println!(\"hello\");\n}\n```";
        let content = format!("intro paragraph\n\n{code}\n\nafter paragraph");
        let doc = parsed(vec![("Doc > Code", "Code", &content)]);
        let chunks = chunk_document(
            &doc,
            &ChunkingConfig {
                target_chars: 45,
                max_chars: 45,
            },
        );
        assert!(
            chunks.iter().any(|c| c.content == code),
            "code fence must stay intact: {chunks:?}"
        );
        assert!(chunks.iter().any(|c| c.content == "intro paragraph"));
        assert!(chunks.iter().any(|c| c.content == "after paragraph"));
    }

    #[test]
    fn oversized_code_block_keeps_its_own_chunk() {
        let code = format!("```rust\n{}\n```", "let x = 1;\n".repeat(20));
        let doc = parsed(vec![("Doc", "Doc", &format!("before\n\n{code}\n\nafter"))]);
        let chunks = chunk_document(
            &doc,
            &ChunkingConfig {
                target_chars: 30,
                max_chars: 30,
            },
        );
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].content, "before");
        assert!(chunks[1].content.starts_with("```rust"));
        assert!(chunks[1].content.ends_with("```"));
        assert_eq!(chunks[2].content, "after");
    }

    #[test]
    fn hard_splits_single_sentence_longer_than_hard_limit() {
        let text = "你好世界".repeat(20);
        let doc = parsed(vec![("Doc", "Doc", &text)]);
        let chunks = chunk_document(
            &doc,
            &ChunkingConfig {
                target_chars: 30,
                max_chars: 30,
            },
        );
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|c| c.content.chars().count() <= 30));
        let joined: String = chunks.iter().map(|c| c.content.as_str()).collect();
        assert_eq!(joined, text);
    }

    #[test]
    fn overlaps_one_complete_sentence_between_body_chunks() {
        let content = "First sentence has four words. Second sentence is also longer. Third sentence has enough words.";
        let doc = parsed(vec![("Doc", "Doc", content)]);
        let chunks = chunk_document(
            &doc,
            &ChunkingConfig {
                target_chars: 35,
                max_chars: 90,
            },
        );
        assert_eq!(chunks.len(), 3, "{chunks:?}");
        assert_eq!(chunks[0].content, "First sentence has four words.");
        assert!(
            chunks[1]
                .content
                .starts_with("First sentence has four words.")
        );
        assert!(
            chunks[1]
                .content
                .contains("Second sentence is also longer.")
        );
        assert!(
            chunks[2]
                .content
                .starts_with("Second sentence is also longer.")
        );
        assert!(
            chunks[2]
                .content
                .contains("Third sentence has enough words.")
        );
    }

    #[test]
    fn blank_lines_inside_code_fence_do_not_split_block() {
        let code = "```python\ndef a():\n    pass\n\ndef b():\n    pass\n```";
        let doc = parsed(vec![("Doc", "Doc", code)]);
        let chunks = chunk_document(
            &doc,
            &ChunkingConfig {
                target_chars: 200,
                max_chars: 200,
            },
        );
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].content, code);
    }

    #[test]
    fn navigation_only_blocks_are_dropped_but_content_lists_are_kept() {
        let content = "[Source](../../src/serde/core/ser/mod.rs.html#192)\n\n[serde](../index.html)::[ser](index.html)\n\n[§](#impl-Error-for-Error)\n\n- [Error](trait.Error.html)\n- [IoError](trait.IoError.html)\n- [Report](struct.Report.html)\n\nSee [the guide](guide.html) for details.";
        let doc = parsed(vec![("Doc", "Doc", content)]);
        let chunks = chunk_document(
            &doc,
            &ChunkingConfig {
                target_chars: 400,
                max_chars: 400,
            },
        );
        assert_eq!(chunks.len(), 1, "{chunks:?}");
        let text = &chunks[0].content;
        assert!(!text.contains("[Source]"));
        assert!(!text.contains("[§]"));
        assert!(!text.contains("serde](../index.html)"));
        assert!(text.contains("[Error](trait.Error.html)"));
        assert!(text.contains("[Report](struct.Report.html)"));
        assert!(text.contains("See [the guide](guide.html) for details."));
    }

    #[test]
    fn drops_same_page_toc_list() {
        let mut toc = String::new();
        for index in 0..40 {
            let _ = writeln!(toc, "- [Section {index}](#section-{index})");
        }
        let content = format!("Intro paragraph stays.\n\n{toc}\n\nClosing paragraph.");
        let doc = parsed(vec![("Doc", "Doc", &content)]);
        let chunks = chunk_document(
            &doc,
            &ChunkingConfig {
                target_chars: 400,
                max_chars: 400,
            },
        );
        assert_eq!(chunks.len(), 1, "{chunks:?}");
        assert!(!chunks[0].content.contains("Section 0"));
        assert!(chunks[0].content.contains("Intro paragraph stays."));
        assert!(chunks[0].content.contains("Closing paragraph."));
    }

    #[test]
    fn code_block_merges_with_surrounding_prose_when_it_fits() {
        let content = "Inspect the status code:\n\n```python\nprint(1)\n```\n\nDone.";
        let doc = parsed(vec![("Doc", "Doc", content)]);
        let chunks = chunk_document(
            &doc,
            &ChunkingConfig {
                target_chars: 200,
                max_chars: 200,
            },
        );
        assert_eq!(chunks.len(), 1, "{chunks:?}");
        assert!(chunks[0].content.contains("Inspect the status code:"));
        assert!(chunks[0].content.contains("```python\nprint(1)\n```"));
        assert!(chunks[0].content.ends_with("Done."));
    }

    #[test]
    fn long_list_block_keeps_line_structure_without_duplicating_prefix() {
        let mut list = String::new();
        for index in 0..6 {
            let _ = writeln!(list, "- item {index} with some words");
        }
        let doc = parsed(vec![("Doc", "Doc", &list)]);
        let chunks = chunk_document(
            &doc,
            &ChunkingConfig {
                target_chars: 60,
                max_chars: 60,
            },
        );
        assert!(chunks.len() >= 2, "{chunks:?}");
        for chunk in &chunks {
            assert!(
                chunk.content.contains('\n'),
                "list lines must stay on separate lines: {chunk:?}"
            );
            assert!(chunk.content.chars().count() <= 60);
        }
        // 第一行只出现在第一个块（以及第二块的重叠前缀）中，不能出现在后续块。
        assert!(chunks[0].content.starts_with("- item 0"));
        for chunk in chunks.iter().skip(2) {
            assert!(!chunk.content.contains("- item 0 with some words"));
        }
    }

    #[test]
    fn indented_code_and_inline_backticks_do_not_open_fences() {
        let content = "Paragraph with ``` inline backticks\n\n    ```\n    indented code\n    ```\n\nnext paragraph";
        let blocks = split_blocks(content);
        assert_eq!(blocks.len(), 3);
        assert!(blocks.iter().all(|b| !b.is_code));
        assert!(
            blocks
                .iter()
                .any(|b| b.text == "Paragraph with ``` inline backticks")
        );
        assert!(
            blocks
                .iter()
                .any(|b| b.text == "```\n    indented code\n    ```")
        );
        assert_eq!(blocks[2].text, "next paragraph");
    }
}
