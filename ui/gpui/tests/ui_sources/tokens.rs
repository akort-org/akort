//! Rust source as tokens without comments, and without what only a test build compiles.

pub fn tokenize_rust(src: &str) -> Vec<&str> {
    let (bytes, mut out, mut i) = (src.as_bytes(), Vec::new(), 0usize);
    while i < src.len() {
        let rest = &src[i..];
        if rest.starts_with("//") {
            i = rest.find('\n').map_or(src.len(), |n| i + n + 1);
            continue;
        }
        if rest.starts_with("/*") {
            let (mut d, mut j) = (1usize, i + 2);
            while j < bytes.len() && d > 0 {
                if bytes[j..].starts_with(b"/*") {
                    d += 1;
                    j += 2;
                } else if bytes[j..].starts_with(b"*/") {
                    d -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            assert_eq!(d, 0, "unterminated block comment");
            i = j;
            continue;
        }
        let ch = rest.chars().next().unwrap();
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        let start = i;
        if ch == '"' {
            i += 1;
            let mut closed = false;
            while i < src.len() {
                let c = src[i..].chars().next().unwrap();
                i += c.len_utf8();
                if c == '\\' && i < src.len() {
                    i += src[i..].chars().next().unwrap().len_utf8();
                } else if c == '"' {
                    closed = true;
                    break;
                }
            }
            assert!(closed, "unterminated string");
        } else if ch == '\'' {
            let mut it = rest.char_indices();
            it.next();
            let hit = it
                .next()
                .and_then(|(_, f)| if f == '\\' { it.next() } else { Some((0, f)) })
                .and_then(|_| it.next())
                .filter(|&(_, c)| c == '\'');
            i = hit.map_or(i + 1, |(o, _)| i + o + 1);
        } else if ch.is_ascii_alphanumeric() || ch == '_' {
            while i < src.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
        } else {
            i += ch.len_utf8();
        }
        out.push(&src[start..i]);
    }
    out
}

pub fn match_delim(toks: &[&str], open_idx: usize, open: &str, close: &str) -> usize {
    assert_eq!(toks[open_idx], open, "expected `{open}` at {open_idx}");
    let mut depth = 0usize;
    for (idx, &t) in toks.iter().enumerate().skip(open_idx) {
        depth = depth + usize::from(t == open) - usize::from(t == close);
        if depth == 0 {
            return idx;
        }
    }
    panic!("unclosed `{open}` at {open_idx}");
}

pub fn find_top<'a>(
    toks: &[&'a str],
    start: usize,
    targets: &[&str],
    stop_semi: bool,
) -> Option<(usize, &'a str)> {
    let (mut p, mut b, mut br) = (0usize, 0usize, 0usize);
    for (idx, &t) in toks.iter().enumerate().skip(start) {
        match t {
            _ if p == 0 && b == 0 && br == 0 && targets.contains(&t) => return Some((idx, t)),
            ";" if stop_semi && p == 0 && b == 0 && br == 0 => return None,
            "(" => p += 1,
            ")" => p = p.saturating_sub(1),
            "[" => b += 1,
            "]" => b = b.saturating_sub(1),
            "{" => br += 1,
            "}" => br = br.saturating_sub(1),
            _ => {}
        }
    }
    None
}

pub fn strip_cfg_test<'a>(toks: &[&'a str]) -> Vec<&'a str> {
    let (mut out, mut i) = (Vec::with_capacity(toks.len()), 0usize);
    while i < toks.len() {
        if toks.get(i..i + 2) != Some(&["#", "["][..]) {
            out.push(toks[i]);
            i += 1;
            continue;
        }
        let end = match_delim(toks, i + 1, "[", "]");
        if toks[i + 2..end] != ["cfg", "(", "test", ")"] {
            out.extend_from_slice(&toks[i..=end]);
            i = end + 1;
            continue;
        }
        i = end + 1;
        while toks.get(i..i + 2) == Some(&["#", "["][..]) {
            i = match_delim(toks, i + 1, "[", "]") + 1;
        }
        let (pos, tok) =
            find_top(toks, i, &[";", "{"], false).expect("unterminated #[cfg(test)] item");
        i = if tok == "{" {
            match_delim(toks, pos, "{", "}") + 1
        } else {
            pos + 1
        };
    }
    out
}
