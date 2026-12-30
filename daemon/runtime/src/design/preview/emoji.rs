// SPDX-License-Identifier: AGPL-3.0-only
use akort_design::ir::{DerivedTextGlyph, VariableValue};
use akort_design_host::StagedDocument;

/// Whether any text of the design may be drawn with an installed emoji font; the engine's own test is private.
pub(super) fn uses_emoji(design: &StagedDocument) -> bool {
    let document = &design.linked.document;
    let resolved = &design.resolved;
    let sources = document.nodes.values();
    let shown = resolved.instances.values().map(|it| &it.effective_node);
    let mut texts = sources.chain(shown).filter_map(|node| node.text.as_ref());
    let mut bound = (resolved.bindings.node_values.values()).flat_map(|fields| fields.values());
    texts.any(|text| has_emoji(&text.content))
        || bound.any(|value| matches!(value, VariableValue::String(text) if has_emoji(text)))
        || document.preserved.as_ref().is_some_and(|saved| {
            let of_nodes = saved.derived_text.values().flat_map(|text| &text.glyphs);
            let of_symbols = (saved.derived_symbol_text.values()).flat_map(|text| &text.glyphs);
            of_nodes
                .chain(of_symbols)
                .any(|glyph: &DerivedTextGlyph| !glyph.emoji_code_points.is_empty())
        })
}

/// Rather too often than too rarely: a wrong yes only costs a cache entry.
pub(super) fn has_emoji(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c,
            // Joiner, keycap and emoji style turn the character next to them into an emoji.
            '\u{200D}' | '\u{20E3}' | '\u{FE0F}'
                | '\u{1F000}'..='\u{1FAFF}'
                // Below U+1F000, only what is an emoji without a style selector.
                | '\u{231A}'..='\u{231B}'
                | '\u{23E9}'..='\u{23EC}'
                | '\u{23F0}'
                | '\u{23F3}'
                | '\u{25FD}'..='\u{25FE}'
                | '\u{2614}'..='\u{2615}'
                | '\u{2648}'..='\u{2653}'
                | '\u{267F}'
                | '\u{2693}'
                | '\u{26A1}'
                | '\u{26AA}'..='\u{26AB}'
                | '\u{26BD}'..='\u{26BE}'
                | '\u{26C4}'..='\u{26C5}'
                | '\u{26CE}'
                | '\u{26D4}'
                | '\u{26EA}'
                | '\u{26F2}'..='\u{26F3}'
                | '\u{26F5}'
                | '\u{26FA}'
                | '\u{26FD}'
                | '\u{2705}'
                | '\u{270A}'..='\u{270B}'
                | '\u{2728}'
                | '\u{274C}'
                | '\u{274E}'
                | '\u{2753}'..='\u{2755}'
                | '\u{2757}'
                | '\u{2795}'..='\u{2797}'
                | '\u{27B0}'
                | '\u{27BF}'
                | '\u{2B1B}'..='\u{2B1C}'
                | '\u{2B50}'
                | '\u{2B55}'
        )
    })
}
