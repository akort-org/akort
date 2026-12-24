// SPDX-License-Identifier: AGPL-3.0-only
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::Path;

use serde_json::{Value, json};

use super::AkortDesignBridgeConfig;
use super::exec::run_subprocess;
use super::project::{extract_tokens_json, sanitize_id};
use super::xml::{XmlNode, parse_xml_tree};
use crate::design::engine::{
    MAX_ARTBOARDS, MAX_COORD, MAX_DEPTH, MAX_LAYERS, MAX_TEXT_BYTES, parse_design,
};

#[doc(hidden)]
pub async fn fetch_metadata_xml(
    bin: &Path,
    jailed_root: &Path,
    rel_file: &str,
    node_id: &str,
    cfg: &AkortDesignBridgeConfig,
) -> Option<String> {
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "akort-daemon", "version": "1.0" }
        }
    });
    let mut call_args = serde_json::Map::new();
    call_args.insert("file".to_owned(), json!(rel_file));
    if !node_id.is_empty() {
        call_args.insert("nodeId".to_owned(), json!(node_id));
    }
    let meta_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "get_metadata",
            "arguments": Value::Object(call_args)
        }
    });
    let payload = format!("{init_req}\n{meta_req}\n");
    let args: Vec<OsString> = [
        OsStr::new("--root"),
        jailed_root.as_os_str(),
        OsStr::new("mcp"),
    ]
    .into_iter()
    .map(OsStr::to_os_string)
    .collect();
    let out = run_subprocess(bin, &args, "mcp", Some(payload.as_bytes()), cfg)
        .await
        .ok()?;
    if !out.status.success() || out.stdout_truncated {
        return None;
    }
    extract_xml_from_rpc_stdout(&out.stdout)
}

fn extract_xml_from_rpc_stdout(stdout: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(stdout).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if val.get("id").and_then(Value::as_u64) != Some(2) {
            continue;
        }
        if val.get("error").is_some() {
            return None;
        }
        let result = val.get("result")?;
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let xml = result
            .get("structuredContent")
            .and_then(|sc| sc.get("xml"))
            .and_then(Value::as_str)
            .or_else(|| {
                result
                    .get("content")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|item| item.get("text"))
                    .and_then(Value::as_str)
            })?;
        let xml = xml.trim();
        if !xml.is_empty() {
            return Some(xml.to_owned());
        }
    }
    None
}

struct IdAlloc {
    used: HashSet<String>,
}

impl IdAlloc {
    fn new() -> Self {
        Self {
            used: HashSet::new(),
        }
    }

    fn alloc(&mut self, raw: &str, fallback: &str) -> String {
        let base = sanitize_id(raw, fallback);
        if self.used.insert(base.clone()) {
            return base;
        }
        for n in 2usize.. {
            let suffix = format!("-{n}");
            let max_prefix = 64usize.saturating_sub(suffix.len());
            let prefix = &base[..base.len().min(max_prefix)];
            let cand = format!("{prefix}{suffix}");
            if self.used.insert(cand.clone()) {
                return cand;
            }
        }
        unreachable!()
    }
}

fn clean_name(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|c| !c.is_control() && !matches!(*c, '\u{FFFE}' | '\u{FFFF}'))
        .take(max_chars)
        .collect()
}

fn clean_text(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw
        .chars()
        .filter(|c| !c.is_control() && !matches!(*c, '\u{FFFE}' | '\u{FFFF}'))
    {
        if out.len() + ch.len_utf8() > MAX_TEXT_BYTES {
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        "Text".to_owned()
    } else {
        out
    }
}

fn clamp_coord(v: f64) -> f64 {
    if v.is_finite() {
        v.clamp(-MAX_COORD, MAX_COORD)
    } else {
        0.0
    }
}

fn pos_dim(v: f64) -> f64 {
    if v.is_finite() && v > 0.0 {
        v.min(MAX_COORD)
    } else {
        1.0
    }
}

fn is_container_tag(tag: &str) -> bool {
    matches!(
        tag,
        "frame" | "group" | "section" | "component" | "component-set" | "instance"
    )
}

struct Projector {
    ids: IdAlloc,
    layers: usize,
}

impl Projector {
    fn convert_children(
        &mut self,
        nodes: &[XmlNode],
        parent_x: f64,
        parent_y: f64,
        depth: usize,
    ) -> Vec<Value> {
        if depth > MAX_DEPTH {
            return Vec::new();
        }
        let mut out = Vec::new();
        for node in nodes {
            if node.is_hidden() || self.layers >= MAX_LAYERS {
                continue;
            }
            if let Some(layer) = self.convert_layer(node, parent_x, parent_y, depth) {
                out.push(layer);
            }
        }
        out
    }

    fn convert_layer(
        &mut self,
        node: &XmlNode,
        parent_x: f64,
        parent_y: f64,
        depth: usize,
    ) -> Option<Value> {
        if self.layers >= MAX_LAYERS || depth > MAX_DEPTH {
            return None;
        }
        self.layers += 1;
        let raw_id = node
            .attr("id")
            .filter(|s| !s.is_empty())
            .or_else(|| node.attr("name"))
            .unwrap_or(&node.tag);
        let id = self.ids.alloc(raw_id, "layer");
        let wx = clamp_coord(node.num_attr("x"));
        let wy = clamp_coord(node.num_attr("y"));
        let rx = clamp_coord(wx - parent_x);
        let ry = clamp_coord(wy - parent_y);
        let w = pos_dim(node.num_attr("width"));
        let h = pos_dim(node.num_attr("height"));

        if matches!(node.tag.as_str(), "text" | "text-path") {
            let label = node
                .attr("name")
                .filter(|s| !s.trim().is_empty())
                .or_else(|| node.attr("id"))
                .unwrap_or("Text");
            let font_size = if (8.0..=153.6).contains(&h) {
                (h / 1.2).clamp(8.0, 128.0)
            } else {
                14.0
            };
            return Some(json!({
                "type": "text",
                "id": id,
                "x": rx,
                "y": ry,
                "text": clean_text(label),
                "font_size": font_size,
            }));
        }

        let has_visible_children = node.children.iter().any(|c| !c.is_hidden());
        if is_container_tag(&node.tag) || (has_visible_children && depth < MAX_DEPTH) {
            let children = if depth < MAX_DEPTH {
                self.convert_children(&node.children, wx, wy, depth + 1)
            } else {
                Vec::new()
            };
            Some(json!({
                "type": "frame",
                "id": id,
                "x": rx,
                "y": ry,
                "width": w,
                "height": h,
                "children": children,
            }))
        } else {
            Some(json!({
                "type": "rect",
                "id": id,
                "x": rx,
                "y": ry,
                "width": w,
                "height": h,
            }))
        }
    }

    fn convert_artboard(&mut self, node: &XmlNode) -> Value {
        let raw_id = node
            .attr("id")
            .filter(|s| !s.is_empty())
            .or_else(|| node.attr("name"))
            .unwrap_or("artboard");
        let id = self.ids.alloc(raw_id, "artboard");
        let raw_name = node.attr("name").unwrap_or(raw_id);
        let name = clean_name(raw_name, 128);
        let ax = clamp_coord(node.num_attr("x"));
        let ay = clamp_coord(node.num_attr("y"));
        let aw = pos_dim(node.num_attr("width"));
        let ah = pos_dim(node.num_attr("height"));
        let children = if is_container_tag(&node.tag) || !node.children.is_empty() {
            self.convert_children(&node.children, ax, ay, 1)
        } else {
            self.convert_layer(node, ax, ay, 1).into_iter().collect()
        };
        let mut obj = serde_json::Map::new();
        obj.insert("id".into(), json!(id));
        if !name.trim().is_empty() {
            obj.insert("name".into(), json!(name));
        }
        obj.insert("x".into(), json!(ax));
        obj.insert("y".into(), json!(ay));
        obj.insert("width".into(), json!(aw));
        obj.insert("height".into(), json!(ah));
        obj.insert("children".into(), Value::Array(children));
        Value::Object(obj)
    }
}

fn collect_artboard_nodes(root: &XmlNode) -> Vec<&XmlNode> {
    let mut boards = Vec::new();
    match root.tag.as_str() {
        "document" => {
            for child in &root.children {
                if child.is_hidden() {
                    continue;
                }
                if child.tag == "page" {
                    for board in &child.children {
                        if !board.is_hidden() && boards.len() < MAX_ARTBOARDS {
                            boards.push(board);
                        }
                    }
                } else if boards.len() < MAX_ARTBOARDS {
                    boards.push(child);
                }
            }
        }
        "page" => {
            for board in &root.children {
                if !board.is_hidden() && boards.len() < MAX_ARTBOARDS {
                    boards.push(board);
                }
            }
        }
        _ => {
            if !root.is_hidden() {
                boards.push(root);
            }
        }
    }
    boards
}

#[doc(hidden)]
pub fn build_inspector_json_from_metadata(
    title: &str,
    metadata_xml: Option<&str>,
    tokens_val: Option<&Value>,
) -> String {
    let Some(xml) = metadata_xml else {
        return String::new();
    };
    let Some(root) = parse_xml_tree(xml) else {
        return String::new();
    };
    let board_nodes = collect_artboard_nodes(&root);
    if board_nodes.is_empty() {
        return String::new();
    }
    let mut proj = Projector {
        ids: IdAlloc::new(),
        layers: 0,
    };
    let artboards: Vec<Value> = board_nodes
        .into_iter()
        .take(MAX_ARTBOARDS)
        .map(|node| proj.convert_artboard(node))
        .collect();
    if artboards.is_empty() {
        return String::new();
    }
    let raw_doc_name = if root.tag == "document" {
        root.attr("name")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(title)
    } else {
        title
    };
    let cleaned = clean_name(raw_doc_name, 128);
    let safe_name = if cleaned.trim().is_empty() {
        "Design Preview"
    } else {
        &cleaned
    };
    let doc = json!({
        "schema_version": 1,
        "name": safe_name,
        "tokens": extract_tokens_json(tokens_val),
        "artboards": artboards,
    });
    serde_json::to_string(&doc)
        .ok()
        .filter(|s| parse_design(s.as_bytes()).is_ok())
        .unwrap_or_default()
}
