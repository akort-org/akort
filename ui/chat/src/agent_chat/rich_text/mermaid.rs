//! Inert Mermaid diagrams: parsing and rendering.

use super::media_blocks::truncate_chars;
use super::*;

fn mermaid_header_card(title: &str, bump: f32) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .w_full()
        .h(px(26.0))
        .px(px(10.0))
        .bg(theme::RAISED)
        .border_b_1()
        .border_color(theme::LINE)
        .child(components::icon("workflow", 12.0, theme::ACCENT))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::MUTED,
            title.to_owned(),
        ))
}

fn render_mermaid_node_pill(label: &str, bump: f32) -> AnyElement {
    div()
        .flex_none()
        .px(px(8.0))
        .py(px(4.0))
        .rounded(px(6.0))
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::LINE)
        .text_size(px(theme::size::CHROME_SMALL + bump))
        .text_color(theme::INK)
        .child(SharedString::from(label.to_owned()))
        .into_any_element()
}

fn render_mermaid_edge_row(edge: &MermaidEdge, bump: f32) -> AnyElement {
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_wrap()
        .gap(px(6.0))
        .min_w_0()
        .text_size(px(theme::size::CHROME_SMALL + bump))
        .text_color(theme::BODY)
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::BODY,
            edge.from.clone(),
        ))
        .child(components::icon("arrow-right", 12.0, theme::ACCENT))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::BODY,
            edge.to.clone(),
        ));
    if let Some(label) = edge.label.as_deref().filter(|s| !s.is_empty()) {
        row = row.child(
            div()
                .flex_none()
                .px(px(6.0))
                .py(px(2.0))
                .rounded(px(4.0))
                .bg(theme::RAISED)
                .text_size(px(theme::size::TRAY_LABEL + bump))
                .text_color(theme::MUTED)
                .child(SharedString::from(label.to_owned())),
        );
    }
    row.into_any_element()
}

pub(super) fn render_mermaid_inert(diagram: &MermaidDiagram, bump: f32) -> AnyElement {
    let card = div()
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .overflow_hidden();

    match diagram {
        MermaidDiagram::Flowchart {
            direction,
            nodes,
            edges,
        } => {
            let mut body = div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .w_full()
                .min_w_0()
                .p(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(components::icon("shapes", 12.0, theme::MUTED))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::MUTED,
                            format!("flowchart {direction}"),
                        )),
                );
            if !nodes.is_empty() {
                let mut pills = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(6.0))
                    .w_full()
                    .min_w_0();
                for node in nodes {
                    pills = pills.child(render_mermaid_node_pill(&node.label, bump));
                }
                body = body.child(pills);
            }
            for edge in edges {
                body = body.child(render_mermaid_edge_row(edge, bump));
            }
            card.child(mermaid_header_card("Mermaid · flowchart", bump))
                .child(body)
                .into_any_element()
        }
        MermaidDiagram::Sequence {
            participants,
            messages,
        } => {
            let mut body = div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .w_full()
                .min_w_0()
                .p(px(10.0));
            if !participants.is_empty() {
                let mut pills = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(6.0))
                    .w_full()
                    .min_w_0();
                for participant in participants {
                    pills = pills.child(render_mermaid_node_pill(participant, bump));
                }
                body = body.child(pills);
            }
            for message in messages {
                let mut row = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_wrap()
                    .gap(px(6.0))
                    .min_w_0()
                    .text_size(px(theme::size::CHROME_SMALL + bump))
                    .text_color(theme::BODY)
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::BODY,
                        message.from.clone(),
                    ))
                    .child(components::icon("arrow-right", 12.0, theme::ACCENT))
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::BODY,
                        message.to.clone(),
                    ));
                if !message.label.is_empty() {
                    row = row.child(
                        div()
                            .min_w_0()
                            .text_color(theme::MUTED)
                            .child(SharedString::from(message.label.clone())),
                    );
                }
                body = body.child(row);
            }
            card.child(mermaid_header_card("Mermaid · sequence", bump))
                .child(body)
                .into_any_element()
        }
        MermaidDiagram::State { transitions } => {
            let mut body = div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .w_full()
                .min_w_0()
                .p(px(10.0));
            for transition in transitions {
                body = body.child(render_mermaid_edge_row(transition, bump));
            }
            card.child(mermaid_header_card("Mermaid · state", bump))
                .child(body)
                .into_any_element()
        }
        MermaidDiagram::RawInert { header, lines } => {
            let mut body = div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .w_full()
                .min_w_0()
                .p(px(10.0))
                .font_family(theme::FONT_MONO)
                .text_size(px(theme::size::MONO_COUNTER + bump))
                .line_height(px(theme::size::MONO_COUNTER_LINE + bump))
                .text_color(theme::MUTED)
                .child(SharedString::from(truncate_chars(header, 120)));
            for line in lines {
                body = body.child(SharedString::from(truncate_chars(line, 200)));
            }
            card.child(mermaid_header_card("Mermaid · inert source", bump))
                .child(body)
                .into_any_element()
        }
    }
}

pub fn parse_inert_mermaid(source: &str) -> Result<MermaidDiagram, SanitizeViolation> {
    sanitize::sanitize_mermaid_source(source)?;
    let normalized = source.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("%%"))
        .collect();
    let Some((&header, rest)) = lines.split_first() else {
        return Ok(MermaidDiagram::RawInert {
            header: String::new(),
            lines: Vec::new(),
        });
    };
    let lowered = header.to_ascii_lowercase();
    if lowered.starts_with("graph") || lowered.starts_with("flowchart") {
        let direction = header
            .split_whitespace()
            .nth(1)
            .unwrap_or("TD")
            .to_ascii_uppercase();
        let (nodes, edges) = parse_flowchart_lines(&lines[1..]);
        return Ok(MermaidDiagram::Flowchart {
            direction,
            nodes,
            edges,
        });
    }
    if lowered == "sequencediagram" {
        let (participants, messages) = parse_sequence_lines(&lines[1..]);
        return Ok(MermaidDiagram::Sequence {
            participants,
            messages,
        });
    }
    if lowered == "statediagram" || lowered == "statediagram-v2" {
        let transitions = parse_state_lines(&lines[1..]);
        return Ok(MermaidDiagram::State { transitions });
    }
    let _ = rest;
    Ok(MermaidDiagram::RawInert {
        header: header.to_owned(),
        lines: lines[1..].iter().map(|line| (*line).to_owned()).collect(),
    })
}

fn parse_mermaid_node_spec(text: &str) -> (String, String) {
    let trimmed = text.trim();
    let mut id_end = 0usize;
    for (idx, ch) in trimmed.char_indices() {
        if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.') {
            id_end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    let id = trimmed[..id_end].to_owned();
    let rest = trimmed[id_end..].trim();
    let label = if let Some(open) = rest.chars().next()
        && matches!(open, '[' | '(' | '{' | '>' | '/')
    {
        let close = match open {
            '[' => ']',
            '(' => ')',
            '{' => '}',
            '>' => ']',
            '/' => '/',
            _ => ']',
        };
        let body =
            rest[open.len_utf8()..].trim_end_matches(|c: char| c == close || c.is_whitespace());
        let body = body
            .trim_start_matches(['[', '(', '{', '>', '/'])
            .trim_end_matches([']', ')', '}', '>', '/']);
        let body = body.trim_matches(|c| c == '"' || c == '\'');
        if body.is_empty() {
            id.clone()
        } else {
            body.to_owned()
        }
    } else {
        id.clone()
    };
    (id, label)
}

fn register_mermaid_node(nodes: &mut Vec<MermaidNode>, id: &str, label: &str) {
    if id.is_empty() {
        return;
    }
    if let Some(existing) = nodes.iter_mut().find(|node| node.id == id) {
        if existing.label == existing.id && label != id {
            existing.label = label.to_owned();
        }
        return;
    }
    nodes.push(MermaidNode {
        id: id.to_owned(),
        label: label.to_owned(),
    });
}

fn parse_flowchart_lines(lines: &[&str]) -> (Vec<MermaidNode>, Vec<MermaidEdge>) {
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for raw_line in lines {
        let line = raw_line.trim();
        if line.starts_with("subgraph") || line == "end" {
            continue;
        }
        if line.starts_with("click ")
            || line.starts_with("style ")
            || line.starts_with("classDef ")
            || line.starts_with("class ")
            || line.starts_with("linkStyle ")
            || line.starts_with("direction ")
        {
            continue;
        }
        if let Some((left, right)) = split_mermaid_edge(line) {
            let (from, from_label) = parse_mermaid_node_spec(&left.0);
            if !from.is_empty() {
                register_mermaid_node(&mut nodes, &from, &from_label);
            }
            let mut current_from = from;
            let mut current_to = right.0;
            let mut current_label = right
                .1
                .or_else(|| (!left.1.is_empty()).then(|| left.1.clone()));
            loop {
                let (to, to_label) = parse_mermaid_node_spec(&current_to);
                if !to.is_empty() {
                    register_mermaid_node(&mut nodes, &to, &to_label);
                }
                if !current_from.is_empty() && !to.is_empty() {
                    edges.push(MermaidEdge {
                        from: current_from.clone(),
                        to: to.clone(),
                        label: current_label.clone(),
                    });
                }
                let Some((next_left, next_right)) = split_mermaid_edge(&current_to) else {
                    break;
                };
                let (next_from, next_from_label) = parse_mermaid_node_spec(&next_left.0);
                current_from = if next_from.is_empty() { to } else { next_from };
                current_label = next_right
                    .1
                    .or_else(|| (!next_from_label.is_empty()).then_some(next_from_label))
                    .or_else(|| (!next_left.1.is_empty()).then_some(next_left.1.clone()));
                current_to = next_right.0;
            }
            continue;
        }
        let (id, label) = parse_mermaid_node_spec(line);
        register_mermaid_node(&mut nodes, &id, &label);
    }
    (nodes, edges)
}

#[allow(clippy::type_complexity)]
fn split_mermaid_edge(line: &str) -> Option<((String, String), (String, Option<String>))> {
    let patterns = [("-.->", 4usize), ("==>", 3usize), ("-->", 3usize)];
    let mut best: Option<(usize, usize)> = None;
    for (pat, len) in patterns {
        if let Some(pos) = line.find(pat) {
            let replace = best.is_none_or(|(b, _)| pos < b);
            if replace {
                best = Some((pos, len));
            }
        }
    }
    let (pos, len) = best?;
    let left_raw = line[..pos].trim();
    let (from_raw, from_label) = extract_inline_edge_label(left_raw);
    if from_raw.trim().is_empty() {
        return None;
    }
    let mut right_raw = line[pos + len..].trim();
    let mut label: Option<String> = None;
    if right_raw.starts_with('|')
        && let Some(end) = right_raw[1..].find('|')
    {
        let raw_label = right_raw[1..1 + end].trim().trim_matches('"');
        if !raw_label.is_empty() {
            label = Some(raw_label.to_owned());
        }
        right_raw = right_raw[2 + end..].trim();
    }
    Some((
        (from_raw.trim().to_owned(), from_label),
        (right_raw.to_owned(), label),
    ))
}

fn extract_inline_edge_label(raw: &str) -> (String, String) {
    if let Some(start) = raw.find('|')
        && let Some(rel_end) = raw[start + 1..].find('|')
    {
        let end = start + 1 + rel_end;
        let label = raw[start + 1..end].trim().trim_matches('"').to_owned();
        let node = format!("{}{}", &raw[..start], &raw[end + 1..]);
        return (node.trim().to_owned(), label);
    }
    (raw.trim().to_owned(), String::new())
}

fn parse_sequence_lines(lines: &[&str]) -> (Vec<String>, Vec<SequenceMessage>) {
    let mut participants: Vec<String> = Vec::new();
    let mut messages = Vec::new();
    let register = |participants: &mut Vec<String>, name: &str| {
        let name = name.trim();
        if !name.is_empty() && !participants.iter().any(|p| p == name) {
            participants.push(name.to_owned());
        }
    };
    for raw_line in lines {
        let line = raw_line.trim();
        if let Some(rest) = line
            .strip_prefix("participant ")
            .or_else(|| line.strip_prefix("actor "))
        {
            let label = rest
                .split_once(" as ")
                .map_or(rest.trim(), |(_, label)| label.trim());
            register(&mut participants, label);
            continue;
        }
        if line.starts_with("Note ") || line.starts_with("loop ") || line.starts_with("end") {
            continue;
        }
        let patterns = ["-->>", "->>", "-->", "->"];
        let mut found: Option<(usize, usize)> = None;
        for pat in patterns {
            if let Some(pos) = line.find(pat)
                && found.is_none_or(|(best, _)| pos < best)
            {
                found = Some((pos, pat.len()));
            }
        }
        if let Some((pos, len)) = found {
            let from = line[..pos].trim();
            let rest = line[pos + len..].trim();
            let (to_raw, label) = match rest.split_once(':') {
                Some((to, label)) => (to.trim(), label.trim().to_owned()),
                None => (rest, String::new()),
            };
            let to = to_raw.trim();
            if from.is_empty() || to.is_empty() {
                continue;
            }
            register(&mut participants, from);
            register(&mut participants, to);
            messages.push(SequenceMessage {
                from: from.to_owned(),
                to: to.to_owned(),
                label,
            });
        }
    }
    (participants, messages)
}

fn parse_state_lines(lines: &[&str]) -> Vec<MermaidEdge> {
    let mut transitions = Vec::new();
    for raw_line in lines {
        let line = raw_line.trim();
        if line.starts_with("note ") || line.starts_with("state ") || line == "}" {
            continue;
        }
        let Some((from, rest)) = line.split_once("-->") else {
            continue;
        };
        let from = from.trim();
        let (to_raw, label) = match rest.split_once(':') {
            Some((to, label)) => (to.trim(), Some(label.trim().to_owned())),
            None => (rest.trim(), None),
        };
        if from.is_empty() || to_raw.is_empty() {
            continue;
        }
        let label = label.filter(|s| !s.is_empty());
        transitions.push(MermaidEdge {
            from: from.to_owned(),
            to: to_raw.to_owned(),
            label,
        });
    }
    transitions
}
