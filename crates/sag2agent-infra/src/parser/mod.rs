//! 文档解析：把本地 Markdown 或 HTML 技术文档转换为结构化知识。
//!
//! HTML 先经过正文提取与导航/脚本清理并转换为 Markdown，再复用同一套 Markdown
//! 章节解析逻辑，保证两种格式产出一致的 [`ParsedDocument`](sag2agent_core::domain::document::ParsedDocument)。

mod html;
mod markdown;

use sag2agent_core::domain::document::{DocumentFormat, ParsedDocument, RawDocument};
use sag2agent_core::error::ProcessingError;
use sag2agent_core::ports::parser::DocumentProcessor;

/// 基于 `pulldown-cmark` 与 `htmd` 的文档处理器。
#[derive(Debug, Clone, Copy, Default)]
pub struct DocumentParser;

impl DocumentProcessor for DocumentParser {
    fn process(&self, document: &RawDocument) -> Result<ParsedDocument, ProcessingError> {
        let content = document.content.as_str();
        if content.trim().is_empty() {
            return Err(ProcessingError::EmptyContent);
        }
        let title_hint = document
            .title_hint
            .as_deref()
            .map(str::trim)
            .filter(|hint| !hint.is_empty());
        match document.format {
            DocumentFormat::Markdown => Ok(markdown::parse_markdown(
                content,
                title_hint,
                &document.fallback_title,
            )),
            DocumentFormat::Html => {
                let (converted, html_title) = html::html_to_markdown(content)?;
                let fallback = match title_hint {
                    Some(_) => document.fallback_title.clone(),
                    None => html_title.unwrap_or_else(|| document.fallback_title.clone()),
                };
                Ok(markdown::parse_markdown(&converted, title_hint, &fallback))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use sag2agent_core::domain::document::{DocumentFormat, RawDocument};

    use super::*;

    fn raw(format: DocumentFormat, content: &str) -> RawDocument {
        RawDocument {
            source_url: "file:///tmp/doc".to_string(),
            format,
            content: content.to_string(),
            title_hint: None,
            fallback_title: "file-stem".to_string(),
        }
    }

    #[test]
    fn rejects_empty_document() {
        let parser = DocumentParser;
        let error = parser
            .process(&raw(DocumentFormat::Markdown, "  \n\t\n"))
            .unwrap_err();
        assert_eq!(error, ProcessingError::EmptyContent);
    }

    #[test]
    fn parses_markdown_into_sections_with_heading_paths() {
        let parser = DocumentParser;
        let document = raw(
            DocumentFormat::Markdown,
            "# Tokio Runtime\n\nIntro paragraph.\n\n## Shutdown\n\nCall `shutdown`.\n\n### Timeouts\n\nUse a timeout.\n\n## Usage\n\nSpawn tasks.\n",
        );
        let parsed = parser.process(&document).unwrap();
        assert_eq!(parsed.title, "Tokio Runtime");
        assert_eq!(parsed.sections.len(), 4);
        assert_eq!(parsed.sections[0].heading_path, "Tokio Runtime");
        assert_eq!(parsed.sections[0].content, "Intro paragraph.");
        assert_eq!(parsed.sections[1].heading_path, "Tokio Runtime > Shutdown");
        assert_eq!(parsed.sections[1].section_title, "Shutdown");
        assert_eq!(parsed.sections[1].content, "Call `shutdown`.");
        assert_eq!(
            parsed.sections[2].heading_path,
            "Tokio Runtime > Shutdown > Timeouts"
        );
        assert_eq!(parsed.sections[3].heading_path, "Tokio Runtime > Usage");
        assert!(parsed.normalized_content.contains("### Timeouts"));
        assert!(parsed.normalized_content.contains("Call `shutdown`."));
    }

    #[test]
    fn preserves_code_blocks_and_inline_markup_verbatim() {
        let parser = DocumentParser;
        let markdown = "# Guide\n\n## Example\n\n```rust\nlet value = compute(\n    1,\n);\n```\n\n- item **one**\n- item *two*\n";
        let parsed = parser
            .process(&raw(DocumentFormat::Markdown, markdown))
            .unwrap();
        let section = &parsed.sections[0];
        assert!(
            section
                .content
                .contains("```rust\nlet value = compute(\n    1,\n);\n```")
        );
        assert!(section.content.contains("- item **one**"));
        assert!(section.content.contains("- item *two*"));
    }

    #[test]
    fn uses_title_hint_over_first_h1_and_falls_back_to_stem() {
        let parser = DocumentParser;
        let mut document = raw(DocumentFormat::Markdown, "# Real Title\n\nBody\n");
        document.title_hint = Some("  Hinted Title  ".to_string());
        assert_eq!(parser.process(&document).unwrap().title, "Hinted Title");

        document.title_hint = None;
        assert_eq!(parser.process(&document).unwrap().title, "Real Title");

        let mut untitled = raw(DocumentFormat::Markdown, "## Only H2\n\nBody\n");
        assert_eq!(parser.process(&untitled).unwrap().title, "file-stem");

        untitled.fallback_title = "   ".to_string();
        assert_eq!(parser.process(&untitled).unwrap().title, "Untitled");
    }

    #[test]
    fn converts_html_main_content_and_skips_navigation() {
        let parser = DocumentParser;
        let html = r#"<!doctype html>
<html>
<head><title>HTML Guide</title><script>alert('x')</script></head>
<body>
<header>Site header</header>
<nav><a href="/other">Other page</a></nav>
<main>
  <h1>HTML Guide</h1>
  <p>Intro text.</p>
  <h2>Install</h2>
  <p>Run <code>cargo add demo</code>.</p>
  <pre><code>cargo build --release</code></pre>
</main>
<footer>Footer links</footer>
</body>
</html>"#;
        let parsed = parser.process(&raw(DocumentFormat::Html, html)).unwrap();
        assert_eq!(parsed.title, "HTML Guide");
        let headings: Vec<&str> = parsed
            .sections
            .iter()
            .map(|section| section.heading_path.as_str())
            .collect();
        assert_eq!(headings, vec!["HTML Guide", "HTML Guide > Install"]);
        assert!(parsed.sections[1].content.contains("cargo add demo"));
        assert!(parsed.sections[1].content.contains("cargo build --release"));
        assert!(!parsed.normalized_content.contains("Other page"));
        assert!(!parsed.normalized_content.contains("Site header"));
        assert!(!parsed.normalized_content.contains("Footer links"));
        assert!(!parsed.normalized_content.contains("alert"));
    }

    #[test]
    fn rustdoc_anchor_links_and_multiple_main_containers_do_not_pollute_sections() {
        let parser = DocumentParser;
        let html = r##"<!doctype html>
<html><head><title>Struct Runtime - tokio</title></head><body>
<nav class="sidebar"><h2>tokio 1.40.0</h2><a href="/other">Other</a></nav>
<main>
  <details class="toggle top-doc" open><summary class="hideme">Expand description</summary><div class="docblock">Crate summary</div></details>
  <h2 id="shutdown"><a class="doc-anchor" href="#shutdown">§</a>Shutdown</h2>
  <p>Call shutdown.</p>
  <h2 id="implementations" class="section-header">Implementations<a href="#implementations" class="anchor">§</a></h2>
  <span class="out-of-band"><a href="src.rs">source</a></span>
</main>
<main>
  <h2 id="sharing"><a class="doc-anchor" href="#sharing">§</a>Sharing</h2>
  <p>Clone the runtime.</p>
</main>
</body></html>"##;
        let parsed = parser.process(&raw(DocumentFormat::Html, html)).unwrap();
        let headings: Vec<&str> = parsed
            .sections
            .iter()
            .map(|section| section.heading_path.as_str())
            .collect();
        assert_eq!(
            headings,
            vec!["Struct Runtime - tokio", "Shutdown", "Sharing"]
        );
        // 顶层文档正文位于 details.toggle.top-doc 内，必须保留；只跳过 hideme 展开标签。
        assert!(parsed.sections[0].content.contains("Crate summary"));
        assert!(parsed.sections[1].content.contains("Call shutdown."));
        assert!(parsed.sections[2].content.contains("Clone the runtime."));
        assert!(!parsed.normalized_content.contains("Other"));
        assert!(!parsed.normalized_content.contains("Expand description"));
        assert!(!parsed.normalized_content.contains("source"));
        // 标题旁的 `§` 锚点必须被移除，不能进入章节路径。
        assert!(!parsed.normalized_content.contains('§'));
        assert!(parsed.normalized_content.contains("Implementations"));
    }

    #[test]
    fn nested_articles_and_footer_articles_are_not_duplicated() {
        let parser = DocumentParser;
        let html = r#"<!doctype html>
<html><head><title>Guide</title></head><body>
<main role="main">
  <h1>Guide</h1>
  <article><h2>Install</h2><p>Run the installer.</p></article>
</main>
<footer id="site-footer">
  <article id="logos"><h3>Logos</h3><p>Logo wall.</p></article>
  <article id="community"><h3>Community</h3><p>Community links.</p></article>
</footer>
</body></html>"#;
        let parsed = parser.process(&raw(DocumentFormat::Html, html)).unwrap();
        assert!(parsed.normalized_content.contains("Run the installer."));
        assert!(!parsed.normalized_content.contains("Logo wall."));
        assert!(!parsed.normalized_content.contains("Community links."));
        assert_eq!(
            parsed
                .normalized_content
                .matches("Run the installer.")
                .count(),
            1
        );
    }

    #[test]
    fn rustdoc_top_doc_block_and_section_headers_are_preserved() {
        let parser = DocumentParser;
        let html = r##"<!doctype html>
<html><head><title>fn sleep - tokio</title></head><body>
<main>
  <h1 class="fqn"><span class="in-band">Function tokio::time::sleep</span></h1>
  <details class="toggle top-doc" open><summary class="hideme"><span>Expand description</span></summary>
  <div class="docblock"><p>The maximum duration for a sleep is 68719476734 milliseconds (approximately 2.2 years).</p></div></details>
  <h2 id="panics" class="section-header">Panics<a href="#panics" class="anchor">§</a></h2>
  <div class="docblock"><p>Panics if the duration is too large.</p></div>
</main>
</body></html>"##;
        let parsed = parser.process(&raw(DocumentFormat::Html, html)).unwrap();
        assert!(
            parsed
                .normalized_content
                .contains("The maximum duration for a sleep is 68719476734 milliseconds")
        );
        assert!(
            parsed
                .normalized_content
                .contains("Panics if the duration is too large.")
        );
        assert!(!parsed.normalized_content.contains("Expand description"));
        assert!(
            parsed
                .sections
                .iter()
                .any(|section| section.heading_path.contains("Panics"))
        );
    }

    #[test]
    fn markdown_frontmatter_does_not_become_a_heading() {
        let parser = DocumentParser;
        let markdown = "---\ntitle: API Guide\nversion: 1.2.3\n---\n\n# API Guide\n\n## Usage\n\nCall `run()`.\n";
        let parsed = parser
            .process(&raw(DocumentFormat::Markdown, markdown))
            .unwrap();
        let headings: Vec<&str> = parsed
            .sections
            .iter()
            .map(|section| section.heading_path.as_str())
            .collect();
        assert_eq!(headings, vec!["API Guide > Usage"]);
        assert!(!parsed.normalized_content.contains("version: 1.2.3"));
        assert!(!parsed.normalized_content.contains("title: API Guide"));
    }

    #[test]
    fn html_title_element_is_used_before_file_stem() {
        let parser = DocumentParser;
        let html =
            "<html><head><title>From Title Tag</title></head><body><p>Body only.</p></body></html>";
        let parsed = parser.process(&raw(DocumentFormat::Html, html)).unwrap();
        assert_eq!(parsed.title, "From Title Tag");
        assert_eq!(parsed.sections.len(), 1);
        assert_eq!(parsed.sections[0].content, "Body only.");
    }

    #[test]
    fn markdown_without_headings_falls_back_to_single_section() {
        let parser = DocumentParser;
        let parsed = parser
            .process(&raw(
                DocumentFormat::Markdown,
                "Just a paragraph.\n\nSecond paragraph.\n",
            ))
            .unwrap();
        assert_eq!(parsed.title, "file-stem");
        assert_eq!(parsed.sections.len(), 1);
        assert_eq!(parsed.sections[0].heading_path, "file-stem");
        assert_eq!(
            parsed.sections[0].content,
            "Just a paragraph.\n\nSecond paragraph."
        );
    }
}
