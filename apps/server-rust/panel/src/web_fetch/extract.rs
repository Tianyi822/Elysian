use super::{Error, Link, Page, RESPONSE_BYTES, Target, clip};
use ego_tree::{NodeRef, iter::Edge};
use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252};
use scraper::{Html, Node};
use std::{borrow::Cow, collections::HashSet};

pub(super) fn extract(
    page: &mut Page,
    target: &Target,
    media_type: &mime::Mime,
    body: &[u8],
) -> Result<(), Error> {
    match media_type.essence_str() {
        "text/html" | "application/xhtml+xml" => {
            let decoded = html_text(body, media_type);
            if decoded.len() > 4 * RESPONSE_BYTES {
                return Err(Error::new(
                    "web-invalid-encoding",
                    "网页字符解码失败或解码后超限",
                ));
            }
            html(page, target, &decoded);
        }
        "text/plain" | "text/markdown" | "application/json" => {
            let json = media_type.essence_str() == "application/json";
            let text = text(
                body,
                (!json)
                    .then(|| media_type.get_param(mime::CHARSET))
                    .flatten(),
            )?;
            if json && serde_json::from_str::<&serde_json::value::RawValue>(&text).is_err() {
                return Err(Error::new("web-invalid-json", "网址返回了无效的 JSON"));
            }
            let text: String = clean(&text)
                .chars()
                .filter(|&r| !r.is_control() || matches!(r, '\n' | '\t'))
                .collect();
            page.text = text.trim().into();
        }
        _ => {
            return Err(Error::new(
                "web-unsupported-content",
                "只支持 HTML、纯文本、Markdown 和 JSON，无法读取此内容类型",
            ));
        }
    }
    if page.text.trim().is_empty() {
        return Err(Error::new(
            "web-empty-content",
            "未读取到网页正文；页面可能需要 JavaScript 或登录",
        ));
    }
    Ok(())
}

fn text<'a>(body: &'a [u8], label: Option<mime::Name<'_>>) -> Result<Cow<'a, str>, Error> {
    let encoding = match label {
        Some(label) => Encoding::for_label(label.as_str().as_bytes())
            .ok_or_else(|| Error::new("web-invalid-encoding", "文本响应的字符编码无法解码"))?,
        None => UTF_8,
    };
    let invalid = || Error::new("web-invalid-encoding", "文本响应不是有效的文本编码");
    let decoded = if encoding == UTF_8 {
        Cow::Borrowed(std::str::from_utf8(body).map_err(|_| invalid())?)
    } else {
        encoding.decode_without_bom_handling(body).0
    };
    if decoded.len() > 4 * RESPONSE_BYTES {
        return Err(invalid());
    }
    Ok(match decoded {
        Cow::Borrowed(text) => Cow::Borrowed(text.strip_prefix('\u{feff}').unwrap_or(text)),
        Cow::Owned(mut text) => {
            if text.starts_with('\u{feff}') {
                text.drain(..'\u{feff}'.len_utf8());
            }
            Cow::Owned(text)
        }
    })
}

fn html_text<'a>(body: &'a [u8], media_type: &mime::Mime) -> Cow<'a, str> {
    if let Some((encoding, offset)) = Encoding::for_bom(body) {
        return encoding.decode_without_bom_handling(&body[offset..]).0;
    }
    let header = media_type
        .get_param(mime::CHARSET)
        .and_then(|label| Encoding::for_label(label.as_str().as_bytes()));
    let encoding = header
        .or_else(|| html_meta_encoding(&body[..body.len().min(1024)]))
        .unwrap_or_else(|| {
            if std::str::from_utf8(body).is_ok() {
                UTF_8
            } else {
                WINDOWS_1252
            }
        });
    encoding.decode_without_bom_handling(body).0
}

fn html_meta_encoding(prefix: &[u8]) -> Option<&'static Encoding> {
    let html = Html::parse_document(&String::from_utf8_lossy(prefix));
    for event in visible(html.tree.root(), true) {
        let Edge::Open(node) = event else {
            continue;
        };
        let Some(meta) = node
            .value()
            .as_element()
            .filter(|node| node.name() == "meta")
        else {
            continue;
        };
        let label = meta.attr("charset").map(str::to_owned).or_else(|| {
            if !meta
                .attr("http-equiv")?
                .eq_ignore_ascii_case("content-type")
            {
                return None;
            }
            let content = meta.attr("content")?.parse::<mime::Mime>().ok()?;
            content
                .get_param(mime::CHARSET)
                .map(|encoding| encoding.as_str().to_owned())
        });
        if let Some(encoding) = label.and_then(|label| Encoding::for_label(label.as_bytes())) {
            return Some(if encoding == UTF_16BE || encoding == UTF_16LE {
                UTF_8
            } else {
                encoding
            });
        }
    }
    None
}

fn html(page: &mut Page, target: &Target, source: &str) {
    let document = Html::parse_document(source);
    let (mut title, mut main, mut article, mut body) = (None, None, None, None);
    for edge in visible(document.tree.root(), true) {
        if let Edge::Open(node) = edge
            && let Some(element) = node.value().as_element()
        {
            match element.name() {
                "title" if title.is_none() => title = Some(node),
                "main" if main.is_none() => main = Some(node),
                "article" if article.is_none() => article = Some(node),
                "body" if body.is_none() => body = Some(node),
                _ => (),
            }
        }
    }
    if let Some(title) = title {
        page.title = node_text(title);
    }
    let Some(root) = main.or(article).or(body) else {
        return;
    };
    let mut writer = Text::default();
    let mut links = HashSet::new();
    let mut pre = 0;
    for edge in visible(root, false) {
        match edge {
            Edge::Open(node) => {
                if let Some(text) = node.value().as_text() {
                    writer.push(text, pre > 0);
                    continue;
                }
                let Some(element) = node.value().as_element() else {
                    continue;
                };
                let tag = element.name();
                if block(tag) || tag == "br" {
                    writer.line();
                }
                if tag == "li" {
                    writer.push("- ", false);
                }
                if tag == "pre" {
                    pre += 1;
                }
                if tag == "a"
                    && page.links.len() < 20
                    && let Some(href) = element.attr("href")
                    && let Ok(link) = target.join(href)
                    && links.insert(link.display.clone())
                {
                    let mut text = node_text(node);
                    clip(&mut text, 512);
                    page.links.push(Link {
                        url: link.display,
                        text,
                    });
                }
            }
            Edge::Close(node) => {
                if let Some(element) = node.value().as_element() {
                    let tag = element.name();
                    if tag == "pre" {
                        pre -= 1;
                    }
                    if matches!(tag, "td" | "th") {
                        writer.push(" ", false);
                    }
                    if block(tag) {
                        writer.line();
                    }
                }
            }
        }
    }
    page.text = writer.value.trim_matches('\n').into();
}

fn visible(root: NodeRef<'_, Node>, include_head: bool) -> impl Iterator<Item = Edge<'_, Node>> {
    let mut hidden = 0;
    root.traverse().filter(move |edge| match *edge {
        Edge::Open(node) => {
            if hidden != 0
                || node.value().as_element().is_some_and(|element| {
                    if include_head && element.name() == "head" {
                        return false;
                    }
                    matches!(
                        element.name(),
                        "script"
                            | "style"
                            | "noscript"
                            | "nav"
                            | "header"
                            | "footer"
                            | "aside"
                            | "template"
                            | "svg"
                            | "canvas"
                            | "iframe"
                            | "object"
                            | "embed"
                            | "form"
                            | "head"
                    ) || element.attr("hidden").is_some()
                        || element
                            .attr("aria-hidden")
                            .is_some_and(|value| value.eq_ignore_ascii_case("true"))
                })
            {
                hidden += 1;
                false
            } else {
                true
            }
        }
        Edge::Close(_) if hidden > 0 => {
            hidden -= 1;
            false
        }
        Edge::Close(_) => true,
    })
}

fn node_text(node: NodeRef<'_, Node>) -> String {
    let mut writer = Text::default();
    for edge in visible(node, false) {
        if let Edge::Open(node) = edge
            && let Some(text) = node.value().as_text()
        {
            writer.push(text, false);
        }
    }
    writer.value.trim().into()
}

fn block(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "div"
            | "section"
            | "article"
            | "main"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "pre"
            | "blockquote"
            | "ul"
            | "ol"
            | "li"
            | "table"
            | "tr"
            | "dl"
            | "dt"
            | "dd"
            | "hr"
    )
}

fn clean(text: &str) -> Cow<'_, str> {
    if text.contains("\r\n") {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

#[derive(Default)]
struct Text {
    value: String,
    space: bool,
}

impl Text {
    fn push(&mut self, text: &str, pre: bool) {
        for ch in clean(text)
            .chars()
            .filter(|r| !r.is_control() || matches!(r, '\n' | '\t'))
        {
            if !pre && ch.is_whitespace() {
                self.space = true;
                continue;
            }
            if self.space && !self.value.is_empty() && !self.value.ends_with('\n') {
                self.value.push(' ');
            }
            self.space = false;
            self.value.push(ch);
        }
    }

    fn line(&mut self) {
        self.space = false;
        if !self.value.is_empty() && !self.value.ends_with('\n') {
            self.value.push('\n');
        }
    }
}

pub(super) fn sniff(body: &[u8]) -> &'static str {
    let body = &body[..body.len().min(512)];
    let skipped = body
        .iter()
        .position(|byte| !matches!(byte, b'\t' | b'\n' | b'\x0c' | b'\r' | b' '))
        .unwrap_or(body.len());
    let start = &body[skipped..];
    const TAGS: &[&[u8]] = &[
        b"<!DOCTYPE HTML",
        b"<HTML",
        b"<HEAD",
        b"<SCRIPT",
        b"<IFRAME",
        b"<H1",
        b"<DIV",
        b"<FONT",
        b"<TABLE",
        b"<A",
        b"<STYLE",
        b"<TITLE",
        b"<B",
        b"<BODY",
        b"<BR",
        b"<P",
        b"<!--",
    ];
    if TAGS.iter().any(|tag| {
        start
            .get(..tag.len())
            .is_some_and(|part| part.eq_ignore_ascii_case(tag))
            && start
                .get(tag.len())
                .is_some_and(|byte| matches!(byte, b' ' | b'>'))
    }) {
        "text/html; charset=utf-8"
    } else if start.starts_with(b"<?xml")
        || body.starts_with(b"%PDF-")
        || body.starts_with(b"%!PS-Adobe-")
        || body.starts_with(b"GIF87a")
        || body.starts_with(b"GIF89a")
        || body.starts_with(b"BM")
        || body.starts_with(b"ID3")
        || body.starts_with(b"OggS\0")
        || body.starts_with(b"wOFF")
        || body.starts_with(b"wOF2")
    {
        "application/octet-stream"
    } else if let Some((encoding, _)) = Encoding::for_bom(body) {
        if encoding == UTF_16LE {
            "text/plain; charset=utf-16le"
        } else if encoding == UTF_16BE {
            "text/plain; charset=utf-16be"
        } else {
            "text/plain; charset=utf-8"
        }
    } else if start
        .iter()
        .any(|byte| matches!(byte, 0x00..=0x08 | 0x0b | 0x0e..=0x1a | 0x1c..=0x1f))
    {
        "application/octet-stream"
    } else {
        "text/plain; charset=utf-8"
    }
}
