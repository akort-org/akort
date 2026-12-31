use super::*;

fn chat(agent_id: &str) -> AgentTarget {
    AgentTarget {
        mission_id: "mission".to_owned(),
        agent_id: agent_id.to_owned(),
        thread_id: format!("thread-{agent_id}"),
    }
}

fn list(agents: &[&str]) -> BackList {
    let mut back = BackList::default();
    for agent in agents {
        back.remember(Some(&chat(agent)));
    }
    back
}

fn any(id: &str) -> Option<String> {
    Some(id.to_owned())
}

#[test]
fn chats_come_back_in_reverse_order() {
    let mut back = list(&["lead", "worker", "worker", "lead"]);
    back.remember(None);
    let order: Vec<_> = std::iter::from_fn(|| back.pop(None, any)).collect();
    assert_eq!(order, ["lead", "worker", "lead"]);
}

#[test]
fn only_the_last_32_chats_are_kept() {
    let names: Vec<String> = (0..40).map(|ix| format!("agent-{ix}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut back = list(&names);
    let order: Vec<_> = std::iter::from_fn(|| back.pop(None, any)).collect();
    assert_eq!(order.len(), 32);
    assert_eq!(order.last().map(String::as_str), Some("agent-8"));
}

#[test]
fn the_open_chat_and_agents_that_went_away_are_skipped() {
    let there = |id: &str| (id != "gone").then(|| id.to_owned());
    let mut back = list(&["lead", "gone", "worker"]);
    assert!(back.leads_back(Some("worker"), there));
    assert_eq!(back.pop(Some("worker"), there).as_deref(), Some("lead"));

    let mut back = list(&["gone", "worker"]);
    assert!(!back.leads_back(Some("worker"), there));
    assert_eq!(back.pop(Some("worker"), there), None);
}

#[test]
fn a_cleared_list_leads_nowhere() {
    let mut back = list(&["lead", "worker"]);
    back.clear();
    assert!(!back.leads_back(None, any));
}
