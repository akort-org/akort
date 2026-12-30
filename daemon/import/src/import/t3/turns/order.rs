// SPDX-License-Identifier: AGPL-3.0-only
//! The newest-first order that an index of a message table gives without a sort.

use crate::import::t3::schema::{IndexColumn, Schema};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::import::t3) struct MessageOrder {
    /// The terms of an `ORDER BY` for the rows of one thread.
    pub sql: String,
    /// Insertion order, which may differ from the time order.
    pub by_rowid: bool,
}

/// The most chronological order any index gives; None when none leads with the thread and holds a usable order.
pub(in crate::import::t3) fn message_order(schema: &Schema, table: &str) -> Option<MessageOrder> {
    let orders = schema.indexes(table).iter();
    let best = orders
        .filter_map(|index| order_of(index))
        .min_by_key(|(rank, _)| *rank);
    best.map(|(_, order)| order)
}

/// A lower rank is closer to `created_at DESC, message_id DESC`.
fn order_of(index: &[IndexColumn]) -> Option<(u8, MessageOrder)> {
    let [thread, rest @ ..] = index else {
        return None;
    };
    if !thread.is("thread_id") {
        return None;
    }
    let Some((at, ties)) = rest.split_first() else {
        let order = MessageOrder {
            sql: "rowid DESC".to_owned(),
            by_rowid: true,
        };
        return Some((3, order));
    };
    if !at.is("created_at") {
        return None;
    }
    // An index is read one way as a whole, so a tie-break turns with the time.
    let direction = |descends: bool| if descends == at.desc { "DESC" } else { "ASC" };
    let (rank, sql) = match ties.first() {
        Some(id) if id.is("message_id") => {
            let tie = direction(id.desc);
            let rank = u8::from(tie == "ASC");
            (rank, format!("created_at DESC, message_id {tie}"))
        }
        // Every index ends with the ascending row id.
        None => (1, format!("created_at DESC, rowid {}", direction(false))),
        Some(_) => (2, "created_at DESC".to_owned()),
    };
    let order = MessageOrder {
        sql,
        by_rowid: false,
    };
    Some((rank, order))
}
