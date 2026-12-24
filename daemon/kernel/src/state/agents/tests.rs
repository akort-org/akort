use super::test_support::agent;
use super::*;

#[test]
fn the_lowest_agent_wins_a_shared_thread_and_its_successor_follows() {
    let mut table = IndexedAgentTable::default();
    for id in ["m", "z", "a"] {
        table.insert(id.into(), agent(id, "shared"));
    }
    assert_eq!(table.on_thread("shared"), Some("a"));
    table.insert("a".into(), agent("a", ""));
    assert_eq!(table.on_thread("shared"), Some("m"));
    assert_eq!(table.on_thread(""), Some("a"));
    table.remove("m");
    assert_eq!(table.on_thread("shared"), Some("z"));
    table.remove("z");
    assert_eq!(table.on_thread("shared"), None);
    assert_eq!(table.by_thread.len(), 1, "no empty bucket stays");
}
