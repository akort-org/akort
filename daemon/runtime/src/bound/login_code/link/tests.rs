use super::*;

const HOSTS: &[&str] = &["accounts.test"];
const LINK: &str = "https://accounts.test/auth?a=1&state=x%2Fy";

fn searched(chunks: &[&[u8]]) -> Option<String> {
    let mut search = LinkSearch::new(HOSTS);
    for chunk in chunks {
        match search.push(chunk) {
            Searched::Nothing => {}
            Searched::Link(link) => return Some(link.to_string()),
            Searched::Full => panic!("the limit was not passed"),
        }
    }
    None
}

#[test]
fn a_link_is_found_wherever_a_cli_puts_it() {
    for text in [
        format!("{LINK}\n"),
        format!("Open this page:\r\n\r\n  {LINK}\r\n\r\nCode: "),
        format!("URL:{LINK} "),
        format!("('{LINK}')"),
        format!("\u{1b}]8;;{LINK}\u{1b}\\here\u{1b}]8;;\u{1b}\\"),
        format!("\u{1b}[4m\u{2192}{LINK}\u{1b}[0m"),
        format!("https://docs.test/help http://accounts.test/ {LINK}\n"),
    ] {
        assert_eq!(
            searched(&[text.as_bytes()]).as_deref(),
            Some(LINK),
            "{text:?}"
        );
    }
    let port = "https://accounts.test:443/auth";
    let found = searched(&[port.as_bytes(), b" "]);
    assert_eq!(found.as_deref(), Some(port));
}

#[test]
fn a_link_on_another_host_is_not_shown() {
    for link in [
        "http://accounts.test/auth",
        "xhttps://accounts.test/auth",
        "https://evil.test/auth",
        "https://accounts.test.evil.test/auth",
        "https://evil-accounts.test/auth",
        "https://evil.accounts.test/auth",
        "https://accounts.test./auth",
        "https://accounts%2Etest/auth",
        "https://ACCOUNTS.test/auth",
        "https://accounts.test@evil.test/auth",
        "https://user@accounts.test/auth",
        "https://user:pw@accounts.test/auth",
        "https://@accounts.test/auth",
        "https://accounts.test:8443/auth",
        "https://accounts.test:/auth",
        "https://accounts.test\\@evil.test/auth",
        "https:///accounts.test/auth",
        "https://evil.test?u=https://accounts.test/auth",
        "http://evil.test/https://accounts.test/auth",
        "://accounts.test/auth",
    ] {
        let found = searched(&[link.as_bytes(), b"\n"]);
        // A backslash ends the word, and what is left before it is a link on the right host.
        let expected = link.contains('\\').then_some("https://accounts.test");
        assert_eq!(found.as_deref(), expected, "{link}");
    }
}

#[test]
fn a_link_is_reported_only_once_it_is_whole() {
    for cut in 1..LINK.len() {
        let (first, rest) = LINK.as_bytes().split_at(cut);
        assert_eq!(searched(&[first]), None);
        assert_eq!(searched(&[first, rest]), None, "it may go on");
        assert_eq!(searched(&[first, rest, b"\n"]).as_deref(), Some(LINK));
    }
}

#[test]
fn styling_around_a_link_does_not_hide_it() {
    for (before, after) in [
        ("\u{1b}[4m", "\u{1b}[0m"),
        ("\u{1b}[1;38;5;12m\u{1b}[4m", "\u{1b}[m"),
        ("\u{1b}(B\u{1b}[m", "\u{1b}(B"),
        ("\u{1b}7\u{1b}[?25l", "\u{1b}8"),
        ("\u{1b}]0;title\u{7}", "\u{7}"),
        ("\u{1b}]0;title\u{1b}\\", "\u{1b}\\"),
        ("\u{1b}]8;id=1;", "\u{7}here\u{1b}]8;;\u{7}"),
        ("Open:\u{1b}[4m", "\u{1b}[0m."),
        // Sequences that never end.
        ("\u{1b}[\n", "\n"),
        ("\u{1b}[12;\n", "\n"),
        ("\u{1b}]0;title ", "\n"),
        ("\u{1b}P1 ", "\n"),
        ("\u{1b}\u{1b}\n", "\n"),
    ] {
        let text = format!("{before}{LINK}{after}");
        let bytes = text.as_bytes();
        assert_eq!(searched(&[bytes]).as_deref(), Some(LINK), "{text:?}");
        for cut in 1..bytes.len() {
            let (first, rest) = bytes.split_at(cut);
            assert_eq!(
                searched(&[first, rest]).as_deref(),
                Some(LINK),
                "{text:?} {cut}"
            );
        }
    }
    let foreign = "\u{1b}[4mhttps://evil.test/\u{1b}[0m\n";
    assert_eq!(searched(&[foreign.as_bytes()]), None);
}

#[test]
fn an_oversized_link_is_passed_over() {
    let of = |length: usize| {
        let start = "https://accounts.test/";
        format!("{start}{}", "a".repeat(length - start.len()))
    };
    let longest = of(MAX_LINK_BYTES);
    let found = searched(&[longest.as_bytes(), b" "]);
    assert_eq!(found.as_deref(), Some(longest.as_str()));
    let text = format!("{} {LINK} ", of(MAX_LINK_BYTES + 1));
    assert_eq!(searched(&[text.as_bytes()]).as_deref(), Some(LINK));
}

#[test]
fn no_more_than_the_limit_is_searched_or_kept() {
    let mut search = LinkSearch::new(HOSTS);
    let room = search.printed.capacity();
    let noise = vec![b' '; MAX_SEARCHED_BYTES - 5];
    assert!(matches!(search.push(&noise), Searched::Nothing));
    assert!(matches!(search.push(LINK.as_bytes()), Searched::Full));
    assert!(matches!(search.push(b" "), Searched::Full));
    assert_eq!(search.printed.len(), MAX_SEARCHED_BYTES);
    assert_eq!(search.printed.capacity(), room);

    let mut search = LinkSearch::new(HOSTS);
    let noise = vec![b' '; MAX_SEARCHED_BYTES - LINK.len() - 1];
    assert!(matches!(search.push(&noise), Searched::Nothing));
    let text = format!("{LINK}\n");
    assert!(matches!(search.push(text.as_bytes()), Searched::Link(_)));
}
