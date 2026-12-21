// SPDX-License-Identifier: AGPL-3.0-only
const MAX_XML_NODES: usize = 16_384;
const MAX_XML_DEPTH: usize = 64;

#[derive(Debug)]
pub(super) struct XmlNode {
    pub(super) tag: String,
    pub(super) attrs: Vec<(String, String)>,
    pub(super) children: Vec<XmlNode>,
}

impl XmlNode {
    pub(super) fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    pub(super) fn is_hidden(&self) -> bool {
        self.attr("visible")
            .is_some_and(|v| v.eq_ignore_ascii_case("false"))
    }

    pub(super) fn num_attr(&self, key: &str) -> f64 {
        self.attr(key)
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .unwrap_or(0.0)
    }
}

fn unescape_xml(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(semi) = after.find(';') else {
            out.push('&');
            rest = after;
            continue;
        };
        let entity = &after[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                if let Some(ch) = u32::from_str_radix(&entity[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
                {
                    out.push(ch);
                }
            }
            _ if entity.starts_with('#') => {
                if let Some(ch) = entity[1..].parse::<u32>().ok().and_then(char::from_u32) {
                    out.push(ch);
                }
            }
            _ => {
                out.push('&');
                out.push_str(entity);
                out.push(';');
            }
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    out
}

fn parse_attrs(mut s: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    while !s.is_empty() {
        s = s.trim_start();
        if s.is_empty() {
            break;
        }
        let Some(eq) = s.find('=') else { break };
        let key = s[..eq].trim();
        s = s[eq + 1..].trim_start();
        let quote = match s.as_bytes().first().copied() {
            Some(q @ (b'"' | b'\'')) => q as char,
            _ => break,
        };
        s = &s[1..];
        let Some(end) = s.find(quote) else { break };
        let val = unescape_xml(&s[..end]);
        if !key.is_empty() {
            attrs.push((key.to_owned(), val));
        }
        s = &s[end + 1..];
    }
    attrs
}

fn find_tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (idx, b) in s.bytes().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(idx),
            None => {}
        }
    }
    None
}

pub(super) fn parse_xml_tree(xml: &str) -> Option<XmlNode> {
    let mut stack: Vec<XmlNode> = Vec::new();
    let mut root: Option<XmlNode> = None;
    let mut total_nodes = 0usize;
    let mut rest = xml;

    while let Some(lt) = rest.find('<') {
        rest = &rest[lt + 1..];
        if let Some(after) = rest.strip_prefix("!--") {
            let end = after.find("-->")?;
            rest = &after[end + 3..];
            continue;
        }
        if rest.starts_with('?') {
            let end = rest.find("?>")?;
            rest = &rest[end + 2..];
            continue;
        }
        if rest.starts_with('!') {
            let end = rest.find('>')?;
            rest = &rest[end + 1..];
            continue;
        }
        let end = find_tag_end(rest)?;
        let token = rest[..end].trim();
        rest = &rest[end + 1..];
        if token.is_empty() {
            continue;
        }
        if let Some(close_name) = token.strip_prefix('/') {
            let close_tag = close_name.trim();
            let node = stack.pop()?;
            if !node.tag.eq_ignore_ascii_case(close_tag) {
                return None;
            }
            if let Some(parent) = stack.last_mut() {
                parent.children.push(node);
            } else {
                root = Some(node);
                break;
            }
            continue;
        }
        let (body, self_closing) = match token.strip_suffix('/') {
            Some(stripped) => (stripped.trim_end(), true),
            None => (token, false),
        };
        let (tag, attr_src) = match body.find(char::is_whitespace) {
            Some(i) => (&body[..i], &body[i..]),
            None => (body, ""),
        };
        if tag.is_empty() {
            return None;
        }
        total_nodes += 1;
        if total_nodes > MAX_XML_NODES {
            return None;
        }
        let node = XmlNode {
            tag: tag.to_ascii_lowercase(),
            attrs: parse_attrs(attr_src),
            children: Vec::new(),
        };
        if self_closing {
            if let Some(parent) = stack.last_mut() {
                parent.children.push(node);
            } else {
                root = Some(node);
                break;
            }
        } else {
            if stack.len() >= MAX_XML_DEPTH {
                return None;
            }
            stack.push(node);
        }
    }
    if !stack.is_empty() {
        return None;
    }
    root
}
