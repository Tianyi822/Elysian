use super::{Error, Result, invalid};
use std::collections::HashMap;
use yaml_rust2::{
    parser::{Event, Parser},
    scanner::{ScanError, TScalarStyle},
};

enum Node {
    Scalar(String, bool),
    Mapping(Vec<(usize, usize)>),
    Sequence,
    Alias(usize),
}

#[derive(Default)]
pub(super) struct Document {
    nodes: Vec<Node>,
    anchors: HashMap<usize, usize>,
    pub(super) root: Option<usize>,
}

impl Document {
    pub(super) fn parse(content: &str) -> Result<Self> {
        let mut parser = Parser::new_from_str(content);
        let mut document = Self::default();
        let _ = parser.next_token().map_err(scan_error)?;
        if parser.next_token().map_err(scan_error)?.0 == Event::DocumentStart {
            let event = parser.next_token().map_err(scan_error)?.0;
            document.root = Some(document.read(&mut parser, event, 0)?);
            let _ = parser.next_token().map_err(scan_error)?;
        }
        Ok(document)
    }

    fn read(
        &mut self,
        parser: &mut Parser<std::str::Chars<'_>>,
        event: Event,
        depth: usize,
    ) -> Result<usize> {
        if depth >= 128 {
            return Err(invalid("compose 文件解析失败：嵌套层级过深"));
        }
        let (node, anchor) = match event {
            Event::Scalar(value, style, anchor, tag) => {
                let null = if let Some(tag) = tag {
                    (tag.handle == "tag:yaml.org,2002:" || tag.handle == "!!")
                        && tag.suffix == "null"
                } else {
                    style == TScalarStyle::Plain
                        && matches!(value.as_str(), "" | "~" | "null" | "Null" | "NULL")
                };
                (Node::Scalar(value, null), anchor)
            }
            Event::Alias(anchor) => (Node::Alias(anchor), 0),
            Event::MappingStart(anchor, _) => {
                let mut fields = Vec::new();
                loop {
                    let event = parser.next_token().map_err(scan_error)?.0;
                    if event == Event::MappingEnd {
                        break;
                    }
                    let key = self.read(parser, event, depth + 1)?;
                    let event = parser.next_token().map_err(scan_error)?.0;
                    let value = self.read(parser, event, depth + 1)?;
                    fields.push((key, value));
                }
                (Node::Mapping(fields), anchor)
            }
            Event::SequenceStart(anchor, _) => {
                loop {
                    let event = parser.next_token().map_err(scan_error)?.0;
                    if event == Event::SequenceEnd {
                        break;
                    }
                    self.read(parser, event, depth + 1)?;
                }
                (Node::Sequence, anchor)
            }
            _ => return Err(invalid("compose 文件解析失败：节点结构错误")),
        };
        let index = self.nodes.len();
        self.nodes.push(node);
        if anchor != 0 {
            self.anchors.insert(anchor, index);
        }
        Ok(index)
    }

    fn node(&self, index: usize) -> Option<&Node> {
        match self.nodes.get(index)? {
            Node::Alias(anchor) => self.anchors.get(anchor).and_then(|id| self.nodes.get(*id)),
            node => Some(node),
        }
    }

    pub(super) fn mapping(&self, index: usize) -> Option<&[(usize, usize)]> {
        match self.node(index)? {
            Node::Mapping(fields) => Some(fields),
            _ => None,
        }
    }

    pub(super) fn scalar(&self, index: usize) -> Option<&str> {
        match self.node(index)? {
            Node::Scalar(value, _) => Some(value),
            _ => None,
        }
    }

    pub(super) fn key(&self, index: usize) -> &str {
        // yaml.Node.Value is empty for collection keys and holds the alias name for alias keys.
        match &self.nodes[index] {
            Node::Scalar(value, _) => value,
            _ => "",
        }
    }

    pub(super) fn is_null(&self, index: usize) -> bool {
        matches!(self.node(index), Some(Node::Scalar(_, true)))
    }

    pub(super) fn get(&self, index: usize, key: &str) -> Option<usize> {
        self.mapping(index)?
            .iter()
            .find_map(|(name, value)| (self.key(*name) == key).then_some(*value))
    }
}

fn scan_error(error: ScanError) -> Error {
    invalid(format!("compose 文件解析失败：{error}"))
}
